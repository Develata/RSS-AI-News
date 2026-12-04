//! R7 L3 / R8: `publish-audit` — the operator's view of unsettled writes
//! with read-only evidence from GitHub, pinned to one head commit, and the
//! confirmations `--found` (optionally at another destination, R8 P5) and
//! `--absent`, prepared without writing (R8 P6) and then recorded, against a
//! real [`GitHubTarget`] over a mock server.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use rss_ai_news_config::RetentionPolicy;
use rss_ai_news_publish::{
    GitHubTarget, GitHubTargetConfig, LocalFsTarget, PublishTarget, RemoteEntry,
};
use rss_ai_news_runtime::{
    AuditAction, AuditConfirm, AuditPlan, AuditRefusal, AuditRequest, PublishFlow,
};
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
const OTHER_BLOB: &str = "0123456789abcdef0123456789abcdef01234567";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OLDER: &str = "2222222222222222222222222222222222222222";
const REGULAR: &str = "100644";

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
/// the recorded write `(path, candidates)` (`None`: legacy), first
/// authorised two days ago.
async fn failed_unknown(pool: &SqlitePool, recorded: Option<(&str, &str)>) -> i64 {
    let id = seed_rendered_publish_record(pool, None, OffsetDateTime::now_utc()).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'failed', last_error_kind = ?, \
         last_error = 'quarantined at upgrade (was stored_local/remote_timeout): timeout', \
         remote_target = 'owner/repo:main', local_stored_at = ?, \
         unverified_write_path = ?, unverified_write_blob_shas = ?, \
         unverified_write_authorized_at = ? WHERE id = ?",
    )
    .bind(MARK)
    .bind(OffsetDateTime::now_utc())
    .bind(recorded.map(|(path, _)| path))
    .bind(recorded.map(|(_, candidates)| candidates))
    .bind(recorded.map(|_| OffsetDateTime::now_utc() - time::Duration::days(2)))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// A file of a mounted commit: `(path, git mode, blob)`.
type RepoFile<'a> = (&'a str, &'a str, &'a str);
/// A mounted commit: `(sha, files)`.
type RepoCommit<'a> = (&'a str, &'a [RepoFile<'a>]);

/// `repo` (`owner/name`) on `server`: branch `branch` points at `head`
/// (`expect` = how often the head may be read, `None` = any), and each of
/// `commits` = (sha, files) holds `files` = (path, git mode, blob): its
/// commit, trees (one per directory) and contents.
async fn mount_repo(
    server: &MockServer,
    repo: &str,
    branch: &str,
    head: &str,
    expect: Option<u64>,
    commits: &[RepoCommit<'_>],
) {
    let ref_mock = Mock::given(method("GET"))
        .and(path(format!("/repos/{repo}/git/ref/heads/{branch}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"object": {"sha": head}})),
        );
    match expect {
        Some(times) => ref_mock.expect(times).mount(server).await,
        None => ref_mock.mount(server).await,
    }
    for (sha, files) in commits {
        let tree_of = |dir: &str| format!("t-{sha}-{}", dir.replace('/', "-"));
        Mock::given(method("GET"))
            .and(path(format!("/repos/{repo}/git/commits/{sha}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"tree": {"sha": tree_of("")}})),
            )
            .mount(server)
            .await;
        let mut trees: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        trees.entry(String::new()).or_default();
        for (file, mode, blob) in *files {
            let parts = file.split('/').collect::<Vec<_>>();
            for depth in 0..parts.len() {
                let dir = parts[..depth].join("/");
                let name = parts[depth];
                let entry = if depth + 1 == parts.len() {
                    serde_json::json!({"path": name, "mode": mode, "type": "blob", "sha": blob})
                } else {
                    let child = parts[..=depth].join("/");
                    serde_json::json!({"path": name, "mode": "040000", "type": "tree", "sha": tree_of(&child)})
                };
                let listing = trees.entry(dir).or_default();
                if !listing.contains(&entry) {
                    listing.push(entry);
                }
            }
            Mock::given(method("GET"))
                .and(path(format!("/repos/{repo}/contents/{file}")))
                .and(query_param("ref", *sha))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"sha": blob})),
                )
                .mount(server)
                .await;
        }
        for (dir, entries) in trees {
            Mock::given(method("GET"))
                .and(path(format!("/repos/{repo}/git/trees/{}", tree_of(&dir))))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"sha": tree_of(&dir), "tree": entries, "truncated": false}),
                ))
                .mount(server)
                .await;
        }
    }
}

/// The commits of `repo` that touched `file` (newest first).
async fn mount_history(server: &MockServer, repo: &str, file: &str, shas: &[&str]) {
    Mock::given(method("GET"))
        .and(path(format!("/repos/{repo}/commits")))
        .and(query_param("path", file))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Array(
            shas.iter()
                .map(|sha| {
                    serde_json::json!({
                        "sha": sha,
                        "commit": {"message": "auto: publish ai", "committer": {"date": "2026-04-28T08:00:00Z"}}
                    })
                })
                .collect(),
        )))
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

async fn commit_and_note(pool: &SqlitePool, id: i64) -> (Option<String>, Option<String>) {
    sqlx::query_as("SELECT commit_sha, last_error FROM publish_records WHERE id = ?")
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

fn found(id: i64) -> AuditRequest<'static> {
    AuditRequest {
        id,
        category_key: None,
        action: AuditAction::Found {
            path: None,
            target: None,
            commit: None,
        },
    }
}

fn refusal(confirm: &AuditConfirm) -> &AuditRefusal {
    match confirm {
        AuditConfirm::Refused { refusal, .. } => refusal,
        AuditConfirm::Confirmed(confirmed) => panic!("confirmed: {confirmed:?}"),
    }
}

/// R8 P6: the audit lists legacy and recorded records with their evidence,
/// every read at one head (read once for the whole invocation): what the
/// current path and the recorded path hold, each labelled with its path
/// and commit, each with its history (the current-render path's too), and
/// where a candidate was seen. Read-only.
#[tokio::test]
async fn audit_pins_one_head_and_labels_every_path_with_its_commit() {
    let (_dir, pool) = make_test_pool().await;
    let legacy = failed_unknown(&pool, None).await;
    let recorded = failed_unknown(&pool, Some(("reports/old/ai.md", CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        Some(1),
        &[(
            HEAD,
            &[
                (CURRENT_PATH, REGULAR, OTHER_BLOB),
                ("reports/old/ai.md", REGULAR, CANDIDATE),
            ],
        )],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[HEAD]).await;
    mount_history(&server, "owner/repo", "reports/old/ai.md", &[HEAD]).await;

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
    assert_eq!(first.evidence.head_commit.as_deref(), Some(HEAD));
    assert_eq!(first.evidence.paths.len(), 1);
    let current = &first.evidence.paths[0];
    assert_eq!(
        (current.role, current.path.as_str(), current.commit.as_str()),
        ("current", CURRENT_PATH, HEAD)
    );
    assert_eq!(
        current.entry,
        Some(RemoteEntry::File {
            blob_sha: OTHER_BLOB.to_string()
        })
    );
    assert_eq!(current.destination, "owner/repo:main");
    assert_eq!(
        current.history.len(),
        1,
        "the current-render path's history"
    );
    assert!(
        first.evidence.errors.is_empty(),
        "{:?}",
        first.evidence.errors
    );

    let second = &records[1];
    assert_eq!(
        second
            .evidence
            .paths
            .iter()
            .map(|item| (
                item.role,
                item.path.as_str(),
                item.commit.as_str(),
                item.candidate
            ))
            .collect::<Vec<_>>(),
        vec![
            ("current", CURRENT_PATH, HEAD, Some(false)),
            ("recorded", "reports/old/ai.md", HEAD, Some(true)),
        ]
    );
    let seen = second.evidence.candidate_seen.as_ref().unwrap();
    assert_eq!(
        (seen.path.as_str(), seen.commit.as_str(), seen.at_head),
        ("reports/old/ai.md", HEAD, true)
    );
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method.as_str() == "GET"),
        "read-only"
    );
    server.verify().await;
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

/// `--found` on a legacy record: a regular file at the current path at the
/// pinned head. Preparing writes nothing (the evidence is shown first);
/// the commit records the receipt at that head and promotes the articles.
#[tokio::test]
async fn found_is_prepared_without_writing_then_recorded_at_the_pinned_head() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        Some(1),
        &[(HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)])],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[HEAD]).await;
    let flow = flow(&pool, Some(github(&server)));

    let AuditPlan::Ready(prepared) = flow
        .audit_prepare(&found(id), &HashMap::new())
        .await
        .unwrap()
    else {
        panic!("ready");
    };
    assert_eq!(
        row(&pool, id).await.1.as_deref(),
        Some(MARK),
        "nothing written yet"
    );
    assert!(
        prepared.describe().contains(HEAD),
        "{}",
        prepared.describe()
    );
    let confirm = prepared
        .record
        .evidence
        .paths
        .iter()
        .find(|item| item.role == "confirm")
        .unwrap();
    assert_eq!(
        (confirm.path.as_str(), confirm.commit.as_str()),
        (CURRENT_PATH, HEAD)
    );

    let AuditConfirm::Confirmed(confirmation) = flow.audit_commit(*prepared).await.unwrap() else {
        panic!("confirmed");
    };
    assert_eq!(confirmation.commit_sha.as_deref(), Some(HEAD));
    assert_eq!(
        row(&pool, id).await,
        (
            "published_remote".to_string(),
            None,
            Some(RECEIPT.to_string())
        )
    );
    // R9 Q10: the decision keeps its evidence with it.
    let (commit, note) = commit_and_note(&pool, id).await;
    assert_eq!(commit.as_deref(), Some(HEAD));
    let note = note.unwrap_or_default();
    for needle in [
        "publish-audit",
        HEAD,
        CURRENT_PATH,
        OTHER_BLOB,
        "row version",
    ] {
        assert!(note.contains(needle), "{needle} in {note}");
    }
    assert!(
        article_states(&pool, id)
            .await
            .iter()
            .all(|state| state == "published")
    );
    server.verify().await;
}

/// R8 P6: `--found` needs a regular file: a symlink, a submodule or nothing
/// at the path is refused, nothing written.
#[tokio::test]
async fn found_refuses_anything_but_a_regular_file() {
    for (mode, kind) in [("120000", "symlink"), ("160000", "submodule")] {
        let (_dir, pool) = make_test_pool().await;
        let id = failed_unknown(&pool, None).await;
        let server = MockServer::start().await;
        mount_repo(
            &server,
            "owner/repo",
            "main",
            HEAD,
            None,
            &[(HEAD, &[(CURRENT_PATH, mode, OTHER_BLOB)])],
        )
        .await;
        mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;

        let refused = flow(&pool, Some(github(&server)))
            .audit_confirm(&found(id), &HashMap::new())
            .await
            .unwrap();

        assert!(
            matches!(refusal(&refused), AuditRefusal::NoFile { reason, .. } if reason.contains(kind)),
            "{refused:?}"
        );
        assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK), "{kind}");
    }
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let server = MockServer::start().await;
    mount_repo(&server, "owner/repo", "main", HEAD, None, &[(HEAD, &[])]).await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;
    let refused = flow(&pool, Some(github(&server)))
        .audit_confirm(&found(id), &HashMap::new())
        .await
        .unwrap();
    assert!(
        matches!(refusal(&refused), AuditRefusal::NoFile { path, .. } if path == CURRENT_PATH),
        "{refused:?}"
    );
}

/// R8 P6: `--found` on a record with candidates: a file that is none of
/// them is refused — unless the path's history since the first
/// authorisation shows one, then the receipt names that commit.
#[tokio::test]
async fn found_on_a_recorded_write_needs_one_of_its_candidates() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        None,
        &[(HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)])],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[HEAD]).await;
    let flow = flow(&pool, Some(github(&server)));

    let refused = flow
        .audit_confirm(&found(id), &HashMap::new())
        .await
        .unwrap();
    assert!(
        matches!(refusal(&refused), AuditRefusal::NotACandidate { blob_sha, .. } if blob_sha == OTHER_BLOB),
        "{refused:?}"
    );
    assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK));

    // The landed report was edited since: the history shows the candidate.
    server.reset().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        None,
        &[
            (HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)]),
            (OLDER, &[(CURRENT_PATH, REGULAR, CANDIDATE)]),
        ],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[HEAD, OLDER]).await;
    let AuditConfirm::Confirmed(confirmation) = flow
        .audit_confirm(&found(id), &HashMap::new())
        .await
        .unwrap()
    else {
        panic!("confirmed");
    };
    assert_eq!(confirmation.commit_sha.as_deref(), Some(OLDER));
    assert_eq!(row(&pool, id).await.0, "published_remote");
}

/// R8 P6: with an explicit category, `--found` and `--absent` refuse a
/// record of another category before anything is read or written.
#[tokio::test]
async fn confirmations_refuse_a_record_of_another_category() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let server = MockServer::start().await;
    let flow = flow(&pool, Some(github(&server)));
    for action in [
        AuditAction::Absent,
        AuditAction::Found {
            path: None,
            target: None,
            commit: None,
        },
    ] {
        let refused = flow
            .audit_confirm(
                &AuditRequest {
                    id,
                    category_key: Some("ml"),
                    action,
                },
                &HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            refusal(&refused),
            &AuditRefusal::OtherCategory {
                id,
                category_key: "ai".to_string(),
                requested: "ml".to_string()
            }
        );
        assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// `--found` at a destination another record holds — one of another
/// category published there, or (R8 P1) one of the same category whose
/// write there is unsettled: refused, naming the holder, nothing written.
#[tokio::test]
async fn found_at_a_held_destination_is_refused() {
    for (state, category, kind, remote_target, write_path) in [
        ("published_remote", "ml", None, RECEIPT, None),
        (
            "stored_local",
            "ai",
            Some(MARK),
            "owner/repo:main",
            Some(CURRENT_PATH),
        ),
    ] {
        let (_dir, pool) = make_test_pool().await;
        let id = failed_unknown(&pool, None).await;
        let holder = seed_rendered_publish_record(&pool, None, OffsetDateTime::now_utc()).await;
        sqlx::query(
            "UPDATE publish_records SET state = ?, category_key = ?, last_error_kind = ?, \
             remote_target = ?, unverified_write_path = ?, unverified_write_blob_shas = ? \
             WHERE id = ?",
        )
        .bind(state)
        .bind(category)
        .bind(kind)
        .bind(remote_target)
        .bind(write_path)
        .bind(write_path.map(|_| OTHER_BLOB))
        .bind(holder)
        .execute(&pool)
        .await
        .unwrap();
        let server = MockServer::start().await;
        mount_repo(
            &server,
            "owner/repo",
            "main",
            HEAD,
            None,
            &[(HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)])],
        )
        .await;
        mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;

        let refused = flow(&pool, Some(github(&server)))
            .audit_confirm(&found(id), &HashMap::new())
            .await
            .unwrap();

        assert_eq!(
            refusal(&refused),
            &AuditRefusal::HeldBy {
                path: CURRENT_PATH.to_string(),
                holder_id: holder
            },
            "{state}"
        );
        assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK));
    }
}

/// `--found` for a record initialised for another destination than the
/// configured one: refused (P5 is the way to name another destination).
#[tokio::test]
async fn found_for_another_destination_is_refused() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    sqlx::query("UPDATE publish_records SET remote_target = 'other/repo:main' WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let server = MockServer::start().await;
    mount_repo(&server, "owner/repo", "main", HEAD, None, &[]).await;

    let refused = flow(&pool, Some(github(&server)))
        .audit_confirm(&found(id), &HashMap::new())
        .await
        .unwrap();

    assert!(
        matches!(refusal(&refused), AuditRefusal::NoDestination { .. }),
        "{refused:?}"
    );
}

/// R8 P5, the reviewer's case: a v0.10.4 report landed in another
/// repository and branch than the record names. `--found --target
/// archive/old:release --path P --commit C` checks the file read-only at
/// that commit of that destination (a regular file), takes that
/// destination's holder check, records its receipt and keeps the original
/// identity in `last_error`. `--target` is for legacy records only; a
/// malformed target or commit is refused.
#[tokio::test]
async fn found_at_another_destination_records_its_receipt() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let server = MockServer::start().await;
    mount_repo(&server, "owner/repo", "main", HEAD, None, &[(HEAD, &[])]).await;
    mount_repo(
        &server,
        "archive/old",
        "release",
        "3333333333333333333333333333333333333333",
        None,
        &[(OLDER, &[("old/ai.md", REGULAR, OTHER_BLOB)])],
    )
    .await;
    let flow = flow(&pool, Some(github(&server)));
    let at = |target: &'static str, commit: Option<&'static str>| AuditRequest {
        id,
        category_key: Some("ai"),
        action: AuditAction::Found {
            path: Some("old/ai.md"),
            target: Some(target),
            commit,
        },
    };

    let bad = flow
        .audit_confirm(&at("archive-old-release", None), &HashMap::new())
        .await
        .unwrap();
    assert!(
        matches!(refusal(&bad), AuditRefusal::BadTarget { .. }),
        "{bad:?}"
    );
    let bad = flow
        .audit_confirm(&at("archive/old:release", Some("abc")), &HashMap::new())
        .await
        .unwrap();
    assert!(
        matches!(refusal(&bad), AuditRefusal::BadCommit { .. }),
        "{bad:?}"
    );

    let AuditConfirm::Confirmed(confirmation) = flow
        .audit_confirm(&at("archive/old:release", Some(OLDER)), &HashMap::new())
        .await
        .unwrap()
    else {
        panic!("confirmed");
    };
    assert_eq!(
        confirmation.receipt_target.as_deref(),
        Some("github://archive/old/release/old/ai.md")
    );
    assert_eq!(
        row(&pool, id).await,
        (
            "published_remote".to_string(),
            None,
            Some("github://archive/old/release/old/ai.md".to_string())
        )
    );
    let (commit, note) = commit_and_note(&pool, id).await;
    assert_eq!(commit.as_deref(), Some(OLDER));
    assert!(
        note.as_deref().is_some_and(
            |note| note.contains("archive/old:release") && note.contains("owner/repo:main")
        ),
        "{note:?}"
    );

    // A record with a recorded write is looked for where it was written.
    let recorded = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let refused = flow
        .audit_confirm(
            &AuditRequest {
                id: recorded,
                ..at("archive/old:release", Some(OLDER))
            },
            &HashMap::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        refusal(&refused),
        &AuditRefusal::TargetForLegacyOnly { id: recorded }
    );
}

/// `--absent`: the evidence is gathered (here GitHub fails, which does not
/// stop it), then the record is ruled absent and its articles released; a
/// record that is no longer an unsettled write is refused.
#[tokio::test]
async fn absent_releases_the_articles_whatever_the_evidence() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some(("reports/old/ai.md", CANDIDATE))).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "x"})))
        .mount(&server)
        .await;
    let flow = flow(&pool, Some(github(&server)));
    let absent = AuditRequest {
        id,
        category_key: Some("ai"),
        action: AuditAction::Absent,
    };

    let AuditConfirm::Confirmed(confirmation) =
        flow.audit_confirm(&absent, &HashMap::new()).await.unwrap()
    else {
        panic!("confirmed");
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
        refusal(&flow.audit_confirm(&absent, &HashMap::new()).await.unwrap()),
        AuditRefusal::NotFailedUnknown { .. }
    ));
}

/// R8 P4: a marked stored_local record whose lease expired is listed and can
/// be confirmed; `--absent` makes it terminal (`failed`, never sent again)
/// and releases its articles.
#[tokio::test]
async fn a_dead_stored_local_record_is_audited_and_absent_is_terminal() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some(("reports/old/ai.md", CANDIDATE))).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', lease_owner = 'gone', \
         lease_expires_at = ? WHERE id = ?",
    )
    .bind(OffsetDateTime::now_utc() - time::Duration::hours(1))
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let flow = flow(&pool, None);

    let records = flow.audit(Some("ai"), &HashMap::new()).await.unwrap();
    assert_eq!(
        records
            .iter()
            .map(|record| (record.id, record.state.as_str()))
            .collect::<Vec<_>>(),
        vec![(id, "stored_local")]
    );

    let confirmed = flow
        .audit_confirm(
            &AuditRequest {
                id,
                category_key: None,
                action: AuditAction::Absent,
            },
            &HashMap::new(),
        )
        .await
        .unwrap();
    assert!(
        matches!(confirmed, AuditConfirm::Confirmed(_)),
        "{confirmed:?}"
    );
    assert_eq!(
        row(&pool, id).await,
        (
            "failed".to_string(),
            Some("remote_write_absent".to_string()),
            Some("owner/repo:main".to_string())
        )
    );
}
// ── R9 ────────────────────────────────────────────────────────────────

/// The commits `e0` … `e10`: eleven commits that touched the path with
/// another regular file, so a commit before them is beyond the history read.
const LONG_HISTORY: [&str; 11] = [
    "e000000000000000000000000000000000000000",
    "e100000000000000000000000000000000000000",
    "e200000000000000000000000000000000000000",
    "e300000000000000000000000000000000000000",
    "e400000000000000000000000000000000000000",
    "e500000000000000000000000000000000000000",
    "e600000000000000000000000000000000000000",
    "e700000000000000000000000000000000000000",
    "e800000000000000000000000000000000000000",
    "e900000000000000000000000000000000000000",
    "ea00000000000000000000000000000000000000",
];

/// A marked `stored_local` record with no lease whose recorded write is
/// `(CURRENT_PATH, CANDIDATE)`: an unsettled write a worker may claim again.
async fn dead_stored_local(pool: &SqlitePool) -> i64 {
    let id = failed_unknown(pool, Some((CURRENT_PATH, CANDIDATE))).await;
    sqlx::query(
        "UPDATE publish_records SET state = 'stored_local', lease_owner = NULL, \
         lease_expires_at = NULL, stage_attempt_count = 0, attempt_count = 1 WHERE id = ?",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn last_error(pool: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT last_error FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// R9 Q1, the reviewers' interleaving (review B1 = dry run #2): the
/// operator's `--absent` is prepared while the report is not there; then a
/// worker claims the record, is cleared to send the same blob again, sends
/// it, loses the receipt and releases (counters refunded, lease gone). The
/// prepared decision is stale: committing it is refused, nothing written.
#[tokio::test]
async fn a_confirmation_prepared_before_a_new_send_is_refused_as_stale() {
    use rss_ai_news_storage::{
        AuthorizeOutcome, ClaimRequest, PublishRecordRepo, PublishRecordRepository, PublishState,
        UnverifiedWriteUpdate, WriteAuthorization,
    };
    // `--absent` (nothing at P) and `--found` (the candidate at P) alike.
    for found in [false, true] {
        let (_dir, pool) = make_test_pool().await;
        let id = dead_stored_local(&pool).await;
        let server = MockServer::start().await;
        let files: &[RepoFile<'_>] = match found {
            true => &[(CURRENT_PATH, REGULAR, CANDIDATE)],
            false => &[],
        };
        mount_repo(&server, "owner/repo", "main", HEAD, None, &[(HEAD, files)]).await;
        mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;
        let flow = flow(&pool, Some(github(&server)));
        let action = match found {
            true => AuditAction::Found {
                path: None,
                target: None,
                commit: None,
            },
            false => AuditAction::Absent,
        };
        let AuditPlan::Ready(prepared) = flow
            .audit_prepare(
                &AuditRequest {
                    id,
                    category_key: Some("ai"),
                    action,
                },
                &HashMap::new(),
            )
            .await
            .unwrap()
        else {
            panic!("ready ({found})");
        };

        // Meanwhile a worker claims, is cleared to send the same blob, and its
        // receipt is lost.
        let repo = PublishRecordRepo::new(pool.clone());
        let now = OffsetDateTime::now_utc();
        let claimed = repo
            .claim_local_for_remote_publish_by_ids(
                &ClaimRequest {
                    owner: "w2".to_string(),
                    now,
                    lease_expires_at: now + time::Duration::minutes(5),
                    batch_size: 1,
                    max_attempts: 5,
                },
                &[id],
            )
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(
            repo.authorize_remote_write(
                "w2",
                &[WriteAuthorization {
                    id,
                    category_key: "ai",
                    target_identity: "owner/repo:main",
                    receipt_target: RECEIPT,
                    path: CURRENT_PATH,
                    blob_sha: CANDIDATE,
                }],
                now + time::Duration::seconds(1),
            )
            .await
            .unwrap(),
            AuthorizeOutcome::Authorized
        );
        assert!(
            repo.release_deferred_retry(
                id,
                "w2",
                PublishState::StoredLocal,
                "receipt not recorded",
                MARK,
                None,
                UnverifiedWriteUpdate::Keep,
                now + time::Duration::seconds(2),
            )
            .await
            .unwrap()
        );

        let outcome = flow.audit_commit(*prepared).await.unwrap();

        assert_eq!(
            refusal(&outcome),
            &AuditRefusal::Stale { id },
            "the decision predates a new send ({found})"
        );
        assert_eq!(
            row(&pool, id).await,
            (
                "stored_local".to_string(),
                Some(MARK.to_string()),
                Some("owner/repo:main".to_string())
            ),
            "nothing written ({found})"
        );
    }
}

/// R9 Q2, review B2 = dry run #6: a manual `--path` with an empty segment
/// would read the same tree entry as the canonical spelling but lock and
/// store another key. It is refused before anything is read.
#[tokio::test]
async fn found_refuses_a_manual_path_that_is_not_canonical() {
    for bad in [
        "reports//AI/2026/20260428.md",
        "reports/./AI/2026/20260428.md",
        "/reports/AI/2026/20260428.md",
        "reports/AI/2026/20260428.md/",
    ] {
        let (_dir, pool) = make_test_pool().await;
        let id = failed_unknown(&pool, None).await;
        let server = MockServer::start().await;
        mount_repo(
            &server,
            "owner/repo",
            "main",
            HEAD,
            None,
            &[(HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)])],
        )
        .await;
        mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;

        let outcome = flow(&pool, Some(github(&server)))
            .audit_confirm(
                &AuditRequest {
                    id,
                    category_key: None,
                    action: AuditAction::Found {
                        path: Some(bad),
                        target: None,
                        commit: None,
                    },
                },
                &HashMap::new(),
            )
            .await
            .unwrap();

        assert!(
            matches!(&outcome, AuditConfirm::Refused { .. }),
            "{bad}: {outcome:?}"
        );
        assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK), "{bad}");
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "{bad}: refused before any read"
        );
    }
}

/// R9 Q2: a record with candidates is confirmed only at its recorded path P;
/// a copy of the report at another path Q does not settle P.
#[tokio::test]
async fn found_on_a_recorded_write_is_bound_to_its_recorded_path() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        None,
        &[(HEAD, &[("reports/archive/ai.md", REGULAR, CANDIDATE)])],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;
    mount_history(&server, "owner/repo", "reports/archive/ai.md", &[HEAD]).await;

    let outcome = flow(&pool, Some(github(&server)))
        .audit_confirm(
            &AuditRequest {
                id,
                category_key: None,
                action: AuditAction::Found {
                    path: Some("reports/archive/ai.md"),
                    target: None,
                    commit: None,
                },
            },
            &HashMap::new(),
        )
        .await
        .unwrap();

    assert!(
        matches!(refusal(&outcome), AuditRefusal::NotTheRecordedPath { .. }),
        "{outcome:?}"
    );
    assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK));
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "refused before any read"
    );
}

/// R9 Q3, review B3: HEAD holds another regular file at P; in commit OLDER,
/// P is a symlink whose target holds the candidate (the Contents API answers
/// with the target's blob). The candidate never was a regular file at P:
/// `--found` is refused.
#[tokio::test]
async fn found_does_not_accept_a_symlink_to_the_candidate_in_the_history() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        None,
        &[
            (HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)]),
            (OLDER, &[(CURRENT_PATH, "120000", CANDIDATE)]),
        ],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[HEAD, OLDER]).await;

    let outcome = flow(&pool, Some(github(&server)))
        .audit_confirm(&found(id), &HashMap::new())
        .await
        .unwrap();

    assert!(
        matches!(&outcome, AuditConfirm::Refused { .. }),
        "{outcome:?}"
    );
    assert_eq!(row(&pool, id).await.1.as_deref(), Some(MARK));
}

/// R9 Q3, the settle side of review B3: the same symlink in the history is
/// not "found"; the record goes to the operator.
#[tokio::test]
async fn settle_does_not_accept_a_symlink_to_the_candidate_in_the_history() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        None,
        &[
            (HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)]),
            (OLDER, &[(CURRENT_PATH, "120000", CANDIDATE)]),
        ],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[HEAD, OLDER]).await;

    flow(&pool, Some(github(&server)))
        .freeze(rss_ai_news_runtime::PublishFreezeOptions {
            category_key: "ai".to_string(),
            max_items: std::num::NonZeroU32::new(50).unwrap(),
            min_importance_score: rss_ai_news_domain::Score0To100::try_new(0).unwrap(),
            include_unscored: true,
            ai_enabled: true,
            candidate_window_hours: 0,
            excerpt_max_chars: 240,
            path_template: None,
        })
        .await;

    assert_eq!(
        row(&pool, id).await,
        (
            "failed".to_string(),
            Some(MARK.to_string()),
            Some("owner/repo:main".to_string())
        ),
        "not found"
    );
}

/// R9 Q4 (E2), review B4 = dry run #5: the record's P was deleted at HEAD;
/// the history shows the candidate in commit OLDER. `--found` records OLDER
/// instead of refusing because HEAD has no file.
#[tokio::test]
async fn found_when_the_recorded_path_was_deleted_at_head_uses_the_history() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        None,
        &[(HEAD, &[]), (OLDER, &[(CURRENT_PATH, REGULAR, CANDIDATE)])],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[HEAD, OLDER]).await;

    let outcome = flow(&pool, Some(github(&server)))
        .audit_confirm(&found(id), &HashMap::new())
        .await
        .unwrap();

    let AuditConfirm::Confirmed(confirmation) = outcome else {
        panic!("confirmed: {outcome:?}");
    };
    assert_eq!(confirmation.commit_sha.as_deref(), Some(OLDER));
    assert_eq!(row(&pool, id).await.0, "published_remote");
    // R9 Q10: the decision keeps its evidence with it.
    let note = last_error(&pool, id).await.unwrap_or_default();
    for needle in [
        "publish-audit",
        "found",
        OLDER,
        HEAD,
        CURRENT_PATH,
        CANDIDATE,
        "row version",
    ] {
        assert!(note.contains(needle), "{needle} in {note}");
    }
}

/// R9 Q4 (E2): the landed commit is older than the ten history commits read;
/// the operator names it with `--commit` (no `--target`): checked on the
/// recorded target and P, recorded with that commit.
#[tokio::test]
async fn found_with_a_commit_beyond_the_history_on_the_recorded_path() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    let mut commits: Vec<RepoCommit<'_>> = vec![(HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)])];
    for sha in LONG_HISTORY {
        commits.push((sha, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)]));
    }
    commits.push((OLDER, &[(CURRENT_PATH, REGULAR, CANDIDATE)]));
    mount_repo(&server, "owner/repo", "main", HEAD, None, &commits).await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &LONG_HISTORY).await;

    let outcome = flow(&pool, Some(github(&server)))
        .audit_confirm(
            &AuditRequest {
                id,
                category_key: Some("ai"),
                action: AuditAction::Found {
                    path: None,
                    target: None,
                    commit: Some(OLDER),
                },
            },
            &HashMap::new(),
        )
        .await
        .unwrap();

    let AuditConfirm::Confirmed(confirmation) = outcome else {
        panic!("confirmed: {outcome:?}");
    };
    assert_eq!(confirmation.commit_sha.as_deref(), Some(OLDER));
    assert_eq!(confirmation.path.as_deref(), Some(CURRENT_PATH));
}

/// R9 Q10 (a): a tree read that fails is "could not check", never "absent";
/// a candidate lookup that fails is "unknown", not "not seen".
#[tokio::test]
async fn evidence_that_could_not_be_read_is_not_shown_as_absent() {
    let (_dir, pool) = make_test_pool().await;
    failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/repo/git/ref/heads/main"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"object": {"sha": HEAD}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "x"})))
        .mount(&server)
        .await;

    let records = flow(&pool, Some(github(&server)))
        .audit(None, &HashMap::new())
        .await
        .unwrap();

    let current = &records[0].evidence.paths[0];
    assert_ne!(
        format!("{:?}", current.entry),
        format!("{:?}", RemoteEntry::Absent),
        "could not check"
    );
    assert_eq!(current.entry, None, "could not check");
    assert_eq!(records[0].evidence.candidate_seen, None);
    assert!(
        records[0].evidence.candidate_unknown,
        "not seen is not known"
    );
}

/// R9 Q10 (c): the decision's evidence — the pinned commit, P, C and the row
/// version — is kept with the state change, in the same statement.
#[tokio::test]
async fn a_confirmation_keeps_its_evidence_with_the_state_change() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(&server, "owner/repo", "main", HEAD, None, &[(HEAD, &[])]).await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;

    let outcome = flow(&pool, Some(github(&server)))
        .audit_confirm(
            &AuditRequest {
                id,
                category_key: None,
                action: AuditAction::Absent,
            },
            &HashMap::new(),
        )
        .await
        .unwrap();

    assert!(matches!(outcome, AuditConfirm::Confirmed(_)), "{outcome:?}");
    let note = last_error(&pool, id).await.unwrap_or_default();
    for needle in ["publish-audit", "absent", HEAD, CURRENT_PATH, CANDIDATE] {
        assert!(note.contains(needle), "{needle} in {note}");
    }
}

/// R9 Q10 (d): `--target` naming the configured destination without
/// `--commit` reuses the one pinned HEAD.
#[tokio::test]
async fn an_explicit_target_equal_to_the_configured_one_reuses_the_pinned_head() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, None).await;
    let server = MockServer::start().await;
    mount_repo(
        &server,
        "owner/repo",
        "main",
        HEAD,
        Some(1),
        &[(HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)])],
    )
    .await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;

    let outcome = flow(&pool, Some(github(&server)))
        .audit_confirm(
            &AuditRequest {
                id,
                category_key: None,
                action: AuditAction::Found {
                    path: Some(CURRENT_PATH),
                    target: Some("owner/repo:main"),
                    commit: None,
                },
            },
            &HashMap::new(),
        )
        .await
        .unwrap();

    assert!(matches!(outcome, AuditConfirm::Confirmed(_)), "{outcome:?}");
    server.verify().await;
}

/// R9 Q13 (E3): HEAD does not hold a candidate, the 2nd of eleven history
/// commits does: found (a positive match within the first ten commits read
/// is found; only "no match and truncated" goes to the operator).
#[tokio::test]
async fn settle_finds_a_match_in_the_second_of_eleven_history_commits() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    let mut commits: Vec<RepoCommit<'_>> = vec![(HEAD, &[(CURRENT_PATH, REGULAR, OTHER_BLOB)])];
    for (n, sha) in LONG_HISTORY.iter().enumerate() {
        let file: &[RepoFile<'_>] = if n == 1 {
            &[(CURRENT_PATH, REGULAR, CANDIDATE)]
        } else {
            &[(CURRENT_PATH, REGULAR, OTHER_BLOB)]
        };
        commits.push((sha, file));
    }
    mount_repo(&server, "owner/repo", "main", HEAD, None, &commits).await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &LONG_HISTORY).await;

    flow(&pool, Some(github(&server)))
        .freeze(rss_ai_news_runtime::PublishFreezeOptions {
            category_key: "ai".to_string(),
            max_items: std::num::NonZeroU32::new(50).unwrap(),
            min_importance_score: rss_ai_news_domain::Score0To100::try_new(0).unwrap(),
            include_unscored: true,
            ai_enabled: true,
            candidate_window_hours: 0,
            excerpt_max_chars: 240,
            path_template: None,
        })
        .await;

    let (commit, _) = commit_and_note(&pool, id).await;
    assert_eq!(row(&pool, id).await.0, "published_remote");
    assert_eq!(commit.as_deref(), Some(LONG_HISTORY[1]));
}

/// R10-4 (F4 c): the HEAD read fails (503), so no candidate was looked for.
/// A record with candidates shows its candidate status as unknown, not "not
/// seen", in the evidence and in the summary its decision keeps; so does a
/// run with no remote target at all.
#[tokio::test]
async fn a_candidate_not_looked_for_is_unknown() {
    let (_dir, pool) = make_test_pool().await;
    let id = failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({"message": "x"})))
        .mount(&server)
        .await;
    let with_target = flow(&pool, Some(github(&server)));

    let records = with_target.audit(None, &HashMap::new()).await.unwrap();
    assert_eq!(records[0].evidence.head_commit, None);
    assert_eq!(records[0].evidence.candidate_seen, None);
    assert!(records[0].evidence.candidate_unknown, "HEAD not read");

    let outcome = with_target
        .audit_confirm(
            &AuditRequest {
                id,
                category_key: None,
                action: AuditAction::Absent,
            },
            &HashMap::new(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, AuditConfirm::Confirmed(_)), "{outcome:?}");
    let note = last_error(&pool, id).await.unwrap_or_default();
    assert!(note.contains("candidate unknown"), "{note}");
    assert!(!note.contains("no candidate seen"), "{note}");

    let (_dir, pool) = make_test_pool().await;
    failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let records = flow(&pool, None)
        .audit(None, &HashMap::new())
        .await
        .unwrap();
    assert!(records[0].evidence.candidate_unknown, "no target");

    // The lookup completed and saw nothing: "not seen", known.
    let (_dir, pool) = make_test_pool().await;
    failed_unknown(&pool, Some((CURRENT_PATH, CANDIDATE))).await;
    let server = MockServer::start().await;
    mount_repo(&server, "owner/repo", "main", HEAD, None, &[(HEAD, &[])]).await;
    mount_history(&server, "owner/repo", CURRENT_PATH, &[]).await;
    let records = flow(&pool, Some(github(&server)))
        .audit(None, &HashMap::new())
        .await
        .unwrap();
    assert_eq!(records[0].evidence.candidate_seen, None);
    assert!(
        !records[0].evidence.candidate_unknown,
        "looked for, not seen"
    );
}
