//! Exact resume observes a past send through the real GitHub adapter.
use rss_ai_news_report::RenderTemplates;
use rss_ai_news_runtime::RuntimeError;
use sha2::{Digest, Sha256};

use super::{
    MockServer, SqlitePool, article_states, flow_for, git_blob_sha, history_github,
    make_failed_unknown, make_test_pool, non_get_requests, record_row, recorded_write,
    seed_stored_local, settled_row, snapshot_articles,
};

const ORIGINAL: &str = "# The original frozen report\n";
const EDITED: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const PATH: &str = "dest/ai.md";

async fn interrupted(pool: &SqlitePool, state: &str, candidates: Option<&str>) -> i64 {
    let id = seed_stored_local(pool).await;
    make_failed_unknown(pool, id, candidates.map(|_| PATH), candidates).await;
    sqlx::query(
        "UPDATE publish_records SET state=?, attempt_count=7, stage_attempt_count=1 WHERE id=?",
    )
    .bind(state)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// This is the shape of the new stored render evidence. The separate legacy
/// branch has the recorded send authorization but predates these artifacts.
async fn add_artifact(pool: &SqlitePool, id: i64, original: &str) {
    let frozen = serde_json::json!({
        "version":1, "category_display_name":"AI", "report_title":"Daily AI",
        "templates": RenderTemplates::default(), "relative_path":"ai.md",
        "local_path":"local/report.md", "remote_identity":"owner/repo:main", "remote_path":PATH
    });
    sqlx::query("INSERT INTO publish_render_artifacts (publish_record_id,frozen_inputs,relative_path,markdown_content,content_sha256) VALUES (?,?,'ai.md',?,?)")
        .bind(id).bind(frozen.to_string()).bind(original.as_bytes())
        .bind(format!("{:x}", Sha256::digest(original.as_bytes())))
        .execute(pool).await.unwrap();
}

#[tokio::test]
async fn exact_resume_accepts_only_the_pinned_head_or_history_and_never_writes() {
    let blob = git_blob_sha(ORIGINAL.as_bytes());
    for state in ["stored_local", "failed"] {
        for from_history in [false, true] {
            let (_dir, pool) = make_test_pool().await;
            let id = interrupted(&pool, state, Some(&blob)).await;
            if state == "stored_local" {
                add_artifact(&pool, id, ORIGINAL).await;
            }
            let other = seed_stored_local(&pool).await;
            let other_before = record_row(&pool, other).await;
            let server = MockServer::start().await;
            let history = [("c1", Some(blob.as_str()))];
            let target = if from_history {
                history_github(&server, Some(EDITED), &history).await
            } else {
                history_github(&server, Some(&blob), &[]).await
            };
            let flow = flow_for(&pool, target, None, 3, 30);
            let receipt = flow.resume_record(id).await.unwrap();
            let commit = if from_history { "c1" } else { "h0" };
            assert_eq!(receipt.started_from, state);
            assert_eq!(receipt.outcome, "remote_receipt_recovered");
            assert_eq!(receipt.record.id, id);
            assert_eq!(receipt.record.commit_sha.as_deref(), Some(commit));
            assert_eq!(receipt.items, 1);
            assert_eq!(
                settled_row(&pool, id).await,
                (
                    "published_remote".into(),
                    None,
                    Some("github://owner/repo/main/dest/ai.md".into()),
                    Some(commit.into())
                )
            );
            assert_eq!(recorded_write(&pool, id).await, (None, None));
            assert_eq!(record_row(&pool, id).await.1, 7);
            assert_eq!(article_states(&pool, id).await, ["published"]);

            let observed = server.received_requests().await.unwrap().len();
            assert!(observed > 0, "must actually verify the commit and file");
            let repeated = flow.resume_record(id).await.unwrap();
            assert_eq!(repeated.outcome, "already_published");
            assert_eq!(repeated.record.commit_sha.as_deref(), Some(commit));
            assert_eq!(server.received_requests().await.unwrap().len(), observed);
            assert!(non_get_requests(&server).await.is_empty());
            assert_eq!(record_row(&pool, other).await, other_before);
            assert_eq!(article_states(&pool, other).await, ["ready_for_publish"]);
        }
    }
}

#[tokio::test]
async fn exact_resume_refuses_unproven_remote_writes_without_spending_or_releasing_articles() {
    let blob = git_blob_sha(ORIGINAL.as_bytes());
    let multiple = format!("{blob},{EDITED}");
    for state in ["stored_local", "failed"] {
        for (case, candidates, head) in [
            ("missing blob", Some(blob.as_str()), None),
            (
                "same name, different bytes",
                Some(blob.as_str()),
                Some(EDITED),
            ),
            (
                "multiple candidates",
                Some(multiple.as_str()),
                Some(blob.as_str()),
            ),
            ("no recorded send evidence", None, Some(EDITED)),
            ("corrupt SHA-256", Some(blob.as_str()), Some(blob.as_str())),
            (
                "frozen bytes do not match the sent blob",
                Some(EDITED),
                Some(EDITED),
            ),
        ] {
            let (_dir, pool) = make_test_pool().await;
            let id = interrupted(&pool, state, candidates).await;
            if candidates.is_some() {
                add_artifact(&pool, id, ORIGINAL).await;
            }
            if case == "corrupt SHA-256" {
                sqlx::query("UPDATE publish_render_artifacts SET content_sha256=? WHERE publish_record_id=?")
                    .bind("0".repeat(64)).bind(id).execute(&pool).await.unwrap();
            }
            let other = seed_stored_local(&pool).await;
            let other_before = record_row(&pool, other).await;
            let before = record_row(&pool, id).await;
            let held = snapshot_articles(&pool, id).await;
            let authorization = recorded_write(&pool, id).await;
            let server = MockServer::start().await;
            let target = history_github(&server, head, &[]).await;
            let flow = flow_for(&pool, target, None, 3, 30);

            for _ in 0..2 {
                let (rejected, reason) = match flow.resume_record(id).await {
                    Err(RuntimeError::PublishResumeRefused { id, reason }) => (id, reason),
                    Err(other) => panic!("{state}: {case} returned the wrong error: {other}"),
                    Ok(receipt) => panic!(
                        "{state}: {case} unexpectedly advanced to {}",
                        receipt.record.state
                    ),
                };
                assert_eq!(rejected, id);
                assert!(reason.contains("publish-audit"), "{case}: {reason}");
                assert_eq!(record_row(&pool, id).await, before);
                assert_eq!(recorded_write(&pool, id).await, authorization);
                assert_eq!(snapshot_articles(&pool, id).await, held);
                assert_eq!(article_states(&pool, id).await, ["ready_for_publish"]);
                assert!(settled_row(&pool, id).await.3.is_none());
                assert!(non_get_requests(&server).await.is_empty());
            }
            assert_eq!(record_row(&pool, other).await, other_before);
            assert_eq!(article_states(&pool, other).await, ["ready_for_publish"]);
        }
    }
}
