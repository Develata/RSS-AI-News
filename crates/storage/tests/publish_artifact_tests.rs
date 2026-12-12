//! SQLite and PostgreSQL execute the same contract against real transactions.
mod common;

use rss_ai_news_storage::{
    AuthorizeOutcome, ClaimRequest, LocalPathHolder, LocalStoreCommit, LocalStoreOutcome,
    NewPublishRecord, NewRenderArtifact, PublishAdvanceExtras, PublishItemRepo,
    PublishItemRepository, PublishRecordRepo, PublishRecordRepository, PublishState,
    PublishTimestampField, StorageError, StoragePool, WriteAuthorization,
};
use time::{Duration, OffsetDateTime};

async fn execute(pool: &StoragePool, sql: &'static str, id: i64) {
    match pool {
        StoragePool::Sqlite(pool) => {
            sqlx::query(sql).bind(id).execute(pool).await.unwrap();
        }
        StoragePool::Postgres(pool) => {
            sqlx::query(sql).bind(id).execute(pool).await.unwrap();
        }
    }
}

fn record(key: &str) -> NewPublishRecord {
    NewPublishRecord {
        idempotency_key: key.to_owned(),
        category_key: "ai".to_owned(),
        report_date: "2026-12-12".to_owned(),
        target_timezone: "UTC".to_owned(),
        render_version: 101,
        selection_policy_version: 102,
        remote_target: Some("o/r:main".to_owned()),
    }
}

async fn return_to_0011(storage: &StoragePool) {
    match storage {
        StoragePool::Sqlite(pool) => sqlx::migrate!("../../migrations/sqlite")
            .undo(pool, 11)
            .await
            .unwrap(),
        StoragePool::Postgres(pool) => sqlx::migrate!("../../migrations/postgres")
            .undo(pool, 11)
            .await
            .unwrap(),
    }
}

async fn verify_upgrade_and_downgrade(storage: &StoragePool) {
    use rss_ai_news_storage::{run_migrations, table_exists};
    return_to_0011(storage).await;
    assert!(
        !table_exists(storage, "publish_render_artifacts")
            .await
            .unwrap()
    );
    execute(storage, "INSERT INTO rule_versions(id, kind, version_tag, description, payload_sha256, status)
      VALUES ($1,'render','legacy','old','r','superseded'),(202,'selection_policy','legacy','old','s','superseded')",201).await;
    execute(storage, "INSERT INTO publish_records(id,idempotency_key,category_key,report_date,target_timezone,
      render_version,selection_policy_version,state,local_path) VALUES ($1,'historical','ai','2026-10-01','UTC',
      201,202,'published_local','/old/report.md')",300).await;
    run_migrations(storage).await.unwrap();
    let repo = PublishRecordRepo::new_with_storage(storage.clone());
    let old = repo.find_by_id(300).await.unwrap().unwrap();
    assert_eq!(old.state, "published_local");
    assert_eq!(old.local_path.as_deref(), Some("/old/report.md"));
    assert!(repo.frozen_inputs(old.id).await.unwrap().is_none());
    assert!(repo.rendered_artifact(old.id).await.unwrap().is_none());
    let new = NewPublishRecord {
        render_version: 201,
        selection_policy_version: 202,
        ..record("pre-downgrade")
    };
    let id = repo
        .create_if_new_with_inputs(&new, "fixture")
        .await
        .unwrap()
        .unwrap();
    return_to_0011(storage).await;
    assert!(
        !table_exists(storage, "publish_render_artifacts")
            .await
            .unwrap()
    );
    assert_eq!(repo.find_by_id(id).await.unwrap().unwrap().state, "pending");
    assert_eq!(
        repo.find_by_id(300).await.unwrap().unwrap().local_path,
        old.local_path
    );
    run_migrations(storage).await.unwrap();
    assert!(repo.frozen_inputs(id).await.unwrap().is_none());
}

async fn verify_artifact_contract(pool: &StoragePool) {
    execute(pool, "INSERT INTO rule_versions (id, kind, version_tag, description, payload_sha256, status)
        VALUES ($1,'render','1','fixture','r','active'), (102,'selection_policy','1','fixture','s','active')", 101).await;
    let repo = PublishRecordRepo::new_with_storage(pool.clone());
    let item = record("concurrent");
    let (left, right) = tokio::join!(
        repo.create_if_new_with_inputs(&item, "A"),
        repo.create_if_new_with_inputs(&item, "B"),
    );
    let (id, inputs) = match (left.unwrap(), right.unwrap()) {
        (Some(id), None) => (id, "A"),
        (None, Some(id)) => (id, "B"),
        outcome => panic!("one idempotency winner required: {outcome:?}"),
    };
    assert_eq!(
        repo.frozen_inputs(id).await.unwrap().as_deref(),
        Some(inputs)
    );
    assert!(repo.rendered_artifact_metadata(id).await.unwrap().is_none());
    // Failure inserting inputs also rolls back the parent.
    assert!(
        repo.create_if_new_with_inputs(&record("invalid"), "")
            .await
            .is_err()
    );
    assert!(
        repo.find_by_idempotency_key("invalid")
            .await
            .unwrap()
            .is_none()
    );

    let old = record("legacy");
    let old_id = repo.create_if_new(&old).await.unwrap().unwrap();
    assert!(
        repo.create_if_new_with_inputs(&old, "later")
            .await
            .unwrap()
            .is_none()
    );
    assert!(repo.frozen_inputs(old_id).await.unwrap().is_none());

    let now = OffsetDateTime::from_unix_timestamp(1_790_000_000).unwrap();
    let request = ClaimRequest {
        owner: "worker".into(),
        now,
        lease_expires_at: now + Duration::minutes(5),
        batch_size: 1,
        max_attempts: 5,
    };
    for rid in [old_id, id] {
        assert_eq!(
            repo.claim_publish_by_ids(&request, PublishState::Pending, &[rid])
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            repo.release_empty_snapshot(rid, "worker", now)
                .await
                .unwrap()
        );
        assert_eq!(
            repo.find_by_id(rid).await.unwrap().unwrap().attempt_count,
            0
        );
        assert!(repo.rendered_artifact(rid).await.unwrap().is_none());
        assert_eq!(
            repo.claim_publish_by_ids(&request, PublishState::Pending, &[rid])
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            repo.release_advance(
                rid,
                "worker",
                PublishState::Pending,
                PublishState::SnapshotFrozen,
                PublishTimestampField::SnapshotFrozenAt,
                now,
                PublishAdvanceExtras::default()
            )
            .await
            .unwrap()
        );
        assert_eq!(
            repo.claim_publish_by_ids(&request, PublishState::SnapshotFrozen, &[rid])
                .await
                .unwrap()
                .len(),
            1
        );
    }
    let artifact = NewRenderArtifact {
        relative_path: "ai/report.md",
        markdown_content: "# 测试\0\r\n",
    };
    assert!(
        !repo
            .commit_rendered_artifact(old_id, "worker", now, &artifact)
            .await
            .unwrap()
    );
    assert!(
        repo.release_advance(
            old_id,
            "worker",
            PublishState::SnapshotFrozen,
            PublishState::Rendered,
            PublishTimestampField::RenderedAt,
            now,
            PublishAdvanceExtras::default()
        )
        .await
        .unwrap()
    );
    assert!(
        !repo
            .release_advance(
                id,
                "worker",
                PublishState::SnapshotFrozen,
                PublishState::Rendered,
                PublishTimestampField::RenderedAt,
                now,
                PublishAdvanceExtras::default()
            )
            .await
            .unwrap()
    );
    assert!(
        !repo
            .commit_rendered_artifact(id, "expired-owner", now, &artifact)
            .await
            .unwrap()
    );
    // Failure writing the artifact undoes the stage CAS.
    let invalid = NewRenderArtifact {
        relative_path: "",
        ..artifact
    };
    assert!(
        repo.commit_rendered_artifact(id, "worker", now, &invalid)
            .await
            .is_err()
    );
    let still_claimed = repo.find_by_id(id).await.unwrap().unwrap();
    assert_eq!(still_claimed.state, "snapshot_frozen");
    assert_eq!(still_claimed.lease_owner.as_deref(), Some("worker"));
    assert!(repo.rendered_artifact(id).await.unwrap().is_none());

    let alternate = NewRenderArtifact {
        relative_path: "ai/other.md",
        markdown_content: "another render\0",
    };
    let (left, right) = tokio::join!(
        repo.commit_rendered_artifact(id, "worker", now, &artifact),
        repo.commit_rendered_artifact(id, "worker", now, &alternate),
    );
    let winner = match (left.unwrap(), right.unwrap()) {
        (true, false) => artifact,
        (false, true) => alternate,
        other => panic!("expected one render, got {other:?}"),
    };
    assert_eq!(
        repo.frozen_inputs(id).await.unwrap().as_deref(),
        Some(inputs)
    );
    let meta = repo.rendered_artifact_metadata(id).await.unwrap().unwrap();
    let body = repo.rendered_artifact(id).await.unwrap().unwrap();
    assert_eq!(body.relative_path, winner.relative_path);
    assert_eq!(meta.relative_path, winner.relative_path);
    assert_eq!(body.markdown_content, winner.markdown_content);
    assert_eq!(body.content_sha256, meta.content_sha256);
    assert_eq!(body.content_sha256.len(), 64);
    let finished = repo.find_by_id(id).await.unwrap().unwrap();
    assert_eq!(finished.rendered_at, Some(now));
    assert!(finished.lease_owner.is_none());
    // The final microsecond before a scheduled retry is still protected.
    // Use a non-second boundary: SQLite clamps a fractional carry at .999.
    execute(
        pool,
        "UPDATE publish_records SET next_attempt_at='2026-12-13T00:00:00.001Z' WHERE id=$1",
        id,
    )
    .await;
    execute(
        pool,
        "UPDATE publish_records SET unverified_write_path='pending.md' WHERE id=$1",
        old_id,
    )
    .await;
    let due = OffsetDateTime::parse(
        "2026-12-13T00:00:00.001Z",
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let retire = |today: &'static str, at| {
        repo.retire_stale_snapshots("ai", "UTC", today, due - Duration::hours(72), at)
    };
    assert!(
        retire("2026-12-13", due - Duration::microseconds(1))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(retire("2026-12-12", due).await.unwrap().is_empty());
    if let StoragePool::Postgres(pg) = pool {
        let mut txn = pg.begin().await.unwrap();
        sqlx::query("SELECT id FROM publish_records WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *txn)
            .await
            .unwrap();
        let skipped =
            tokio::time::timeout(std::time::Duration::from_secs(3), retire("2026-12-13", due))
                .await
                .expect("retirement must skip the locked report")
                .unwrap();
        assert!(skipped.is_empty());
        txn.rollback().await.unwrap();
    }
    assert_eq!(retire("2026-12-13", due).await.unwrap(), [id]);
    assert!(retire("2026-12-13", due).await.unwrap().is_empty());
    assert_eq!(
        repo.find_by_id(old_id).await.unwrap().unwrap().state,
        "rendered"
    );
    assert_eq!(
        repo.frozen_inputs(id).await.unwrap().as_deref(),
        Some(inputs)
    );
    assert_eq!(repo.rendered_artifact(id).await.unwrap().unwrap(), body);
    // Metadata remains cheap even when the persisted bytes disagree with their digest.
    let corrupt =
        "UPDATE publish_render_artifacts SET markdown_content = $1 WHERE publish_record_id = $2";
    match pool {
        StoragePool::Sqlite(pool) => {
            sqlx::query(corrupt)
                .bind(b"changed".as_slice())
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
        StoragePool::Postgres(pool) => {
            sqlx::query(corrupt)
                .bind(b"changed".as_slice())
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
    }
    assert!(matches!(
        repo.rendered_artifact(id).await,
        Err(StorageError::Corruption(_))
    ));
    assert_eq!(
        repo.rendered_artifact_metadata(id).await.unwrap(),
        Some(meta)
    );
    assert_eq!(
        PublishItemRepo::new_with_storage(pool.clone())
            .count_by_publish_record(id)
            .await
            .unwrap(),
        0
    );
}

async fn verify_exact_destination_guard(pool: &StoragePool) {
    let now = OffsetDateTime::now_utc();
    let repo = PublishRecordRepo::new_with_storage(pool.clone());
    let older = repo.create_if_new(&record("older")).await.unwrap().unwrap();
    let newer = repo.create_if_new(&record("newer")).await.unwrap().unwrap();
    execute(
        pool,
        "UPDATE publish_records SET state='rendered',lease_owner='store' WHERE id=$1",
        older,
    )
    .await;
    execute(
        pool,
        "UPDATE publish_records SET state='published_remote', local_path='/out/ai.md',
      remote_target='github://o/r/main/ai.md' WHERE id=$1",
        newer,
    )
    .await;
    let commit = LocalStoreCommit {
        id: older,
        owner: "store",
        category_key: "ai",
        local_path: "/out/ai.md",
        pending_rename: Some("/out/ai.tmp"),
        to: PublishState::StoredLocal,
        promote_article_ids: vec![],
        extras: PublishAdvanceExtras::default(),
        now,
    };
    assert_eq!(
        repo.commit_local_store_exact(&commit).await.unwrap(),
        LocalStoreOutcome::HeldBy(LocalPathHolder {
            id: newer,
            category_key: "ai".into()
        })
    );
    let row = repo.find_by_id(older).await.unwrap().unwrap();
    assert_eq!(row.state, "rendered");
    assert!(row.local_pending_rename.is_none());
    assert_eq!(
        repo.commit_local_store(&commit).await.unwrap(),
        LocalStoreOutcome::Committed
    );
    assert_eq!(
        repo.find_by_id(older)
            .await
            .unwrap()
            .unwrap()
            .local_pending_rename
            .as_deref(),
        Some("/out/ai.tmp")
    );
    execute(
        pool,
        "UPDATE publish_records SET lease_owner='remote' WHERE id=$1",
        older,
    )
    .await;
    let member = WriteAuthorization {
        id: older,
        category_key: "ai",
        target_identity: "o/r:main",
        receipt_target: "github://O/R/main/ai.md",
        path: "ai.md",
        blob_sha: "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
    };
    assert_eq!(
        repo.find_remote_destination_holder_exact(&member)
            .await
            .unwrap(),
        Some(newer)
    );
    assert!(
        repo.find_remote_destination_holder(&member)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        repo.authorize_remote_write_exact("remote", &[member], now)
            .await
            .unwrap(),
        AuthorizeOutcome::HeldBy {
            record_id: older,
            holder_id: newer
        }
    );
    assert!(
        repo.find_by_id(older)
            .await
            .unwrap()
            .unwrap()
            .last_error_kind
            .is_none()
    );
    assert_eq!(
        repo.authorize_remote_write("remote", &[member], now)
            .await
            .unwrap(),
        AuthorizeOutcome::Authorized
    );
    assert!(
        repo.find_failed_unknown(newer, now)
            .await
            .unwrap()
            .is_none()
    );
    execute(
        pool,
        "UPDATE publish_records SET state='failed', lease_owner=NULL WHERE id=$1",
        older,
    )
    .await;
    let unsettled = repo.list_failed_unknown(Some("ai"), now).await.unwrap();
    assert_eq!(unsettled.len(), 1);
    assert_eq!(
        repo.find_failed_unknown(older, now).await.unwrap().as_ref(),
        unsettled.first()
    );
}

async fn verify_final_install_serialization(pool: &StoragePool) {
    use rss_ai_news_storage::LocalInstallDecision;
    let repo = PublishRecordRepo::new_with_storage(pool.clone());
    let first = repo
        .create_if_new(&record("first install"))
        .await
        .unwrap()
        .unwrap();
    let later = repo
        .create_if_new(&record("later install"))
        .await
        .unwrap()
        .unwrap();
    let path = "/out/install.md";
    let first_temp = "/out/first.tmp";
    let later_temp = "/out/later.tmp";
    for (id, temp) in [(first, first_temp), (later, later_temp)] {
        execute(
            pool,
            "UPDATE publish_records SET state='rendered', lease_owner='store' WHERE id=$1",
            id,
        )
        .await;
        let commit = LocalStoreCommit {
            id,
            owner: "store",
            category_key: "ai",
            local_path: path,
            pending_rename: Some(temp),
            to: PublishState::PublishedLocal,
            promote_article_ids: vec![],
            extras: PublishAdvanceExtras::default(),
            now: OffsetDateTime::now_utc(),
        };
        assert_eq!(
            repo.commit_local_store(&commit).await.unwrap(),
            LocalStoreOutcome::Committed
        );
    }
    let LocalInstallDecision::Current(guard) = repo
        .lock_local_install(later, later_temp, path)
        .await
        .unwrap()
    else {
        panic!("latest commit must own the install");
    };
    // Probe immediately on a separate connection. No scheduler sleeps:
    // neither a same-path PG commit nor a SQLite write can enter during the install.
    match pool {
        StoragePool::Sqlite(p) => {
            let mut other = p.acquire().await.unwrap();
            sqlx::query("PRAGMA busy_timeout=0")
                .execute(&mut *other)
                .await
                .unwrap();
            let err = sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut *other)
                .await
                .unwrap_err();
            assert!(matches!(err,sqlx::Error::Database(ref db) if db.code().as_deref()==Some("5")));
            sqlx::query("PRAGMA busy_timeout=5000")
                .execute(&mut *other)
                .await
                .unwrap();
        }
        StoragePool::Postgres(p) => {
            assert!(
                !sqlx::query_scalar::<_, bool>(
                    "SELECT pg_try_advisory_xact_lock(hashtextextended('local:' || $1, 0))"
                )
                .bind(path)
                .fetch_one(p)
                .await
                .unwrap()
            );
        }
    }
    // An I/O failure drops the guard. The same install can be retried.
    drop(guard);
    let LocalInstallDecision::Current(retry) = repo
        .lock_local_install(later, later_temp, path)
        .await
        .unwrap()
    else {
        panic!("failed install must keep pending marker");
    };
    retry.complete().await.unwrap();
    assert!(matches!(
        repo.lock_local_install(first, first_temp, path)
            .await
            .unwrap(),
        LocalInstallDecision::Superseded
    ));
    assert!(
        repo.find_by_id(first)
            .await
            .unwrap()
            .unwrap()
            .local_pending_rename
            .is_none()
    );
    assert!(matches!(
        repo.lock_local_install(later, later_temp, path)
            .await
            .unwrap(),
        LocalInstallDecision::Missing
    ));
}

#[tokio::test]
async fn sqlite_render_artifact_transactions_and_exact_destination_guards() {
    let (_dir, pool) = common::make_test_pool_with_connections(3).await;
    let storage = StoragePool::Sqlite(pool);
    verify_upgrade_and_downgrade(&storage).await;
    verify_artifact_contract(&storage).await;
    verify_exact_destination_guard(&storage).await;
    verify_final_install_serialization(&storage).await;
}

#[tokio::test]
#[ignore = "requires Docker"]
async fn postgres_render_artifact_transactions_and_exact_destination_guards() {
    let ctx = common::pg::make_pg_test_pool().await;
    verify_upgrade_and_downgrade(ctx.storage_pool()).await;
    verify_artifact_contract(ctx.storage_pool()).await;
    verify_exact_destination_guard(ctx.storage_pool()).await;
    verify_final_install_serialization(ctx.storage_pool()).await;
}
