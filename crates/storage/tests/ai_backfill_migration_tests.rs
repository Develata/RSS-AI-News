//! Migration 0014 must not let an older worker silently rerender an unfinished backfill.
mod common;

use rss_ai_news_storage::{
    ArticleAiResultRepo, ClaimedAiResult, StorageError, StoragePool, applied_migration_versions,
    repo::ai_input::{AiInputRepository, Attempt},
    table_exists,
};
use sqlx::migrate::MigrateError;

async fn execute(db: &StoragePool, sql: &'static str) {
    match db {
        StoragePool::Sqlite(pool) => {
            sqlx::raw_sql(sql).execute(pool).await.unwrap();
        }
        StoragePool::Postgres(pool) => {
            sqlx::raw_sql(sql).execute(pool).await.unwrap();
        }
    }
}

async fn count(db: &StoragePool, sql: &'static str) -> i64 {
    match db {
        StoragePool::Sqlite(pool) => sqlx::query_scalar(sql).fetch_one(pool).await.unwrap(),
        StoragePool::Postgres(pool) => sqlx::query_scalar(sql).fetch_one(pool).await.unwrap(),
    }
}

async fn upgrade(db: &StoragePool) {
    match db {
        StoragePool::Sqlite(pool) => {
            sqlx::migrate!("../../migrations/sqlite")
                .run_to(14, pool)
                .await
        }
        StoragePool::Postgres(pool) => {
            sqlx::migrate!("../../migrations/postgres")
                .run_to(14, pool)
                .await
        }
    }
    .unwrap();
}

async fn downgrade(db: &StoragePool) -> Result<(), MigrateError> {
    match db {
        StoragePool::Sqlite(pool) => {
            sqlx::migrate!("../../migrations/sqlite")
                .undo(pool, 13)
                .await
        }
        StoragePool::Postgres(pool) => {
            // SQLx 0.9 does not release its session lock if a down script fails.
            // Close that connection so a subsequent process can retry the migration.
            let mut conn = pool.acquire().await.unwrap();
            let result = sqlx::migrate!("../../migrations/postgres")
                .undo(&mut *conn, 13)
                .await;
            conn.close().await.unwrap();
            result
        }
    }
}

async fn assert_schema(db: &StoragePool, upgraded: bool) {
    let versions = applied_migration_versions(db).await.unwrap();
    assert_eq!(
        versions.last().copied(),
        Some(if upgraded { 14 } else { 13 })
    );
    for name in ["ai_backfill_definitions", "ai_backfill_attempts"] {
        assert_eq!(table_exists(db, name).await.unwrap(), upgraded, "{name}");
    }
    let sql = match db {
        StoragePool::Sqlite(_) => {
            "SELECT COUNT(*) FROM pragma_table_info('article_ai_results')
            WHERE name IN ('input_origin','input_json','input_sha256','input_block_reason')"
        }
        StoragePool::Postgres(_) => {
            "SELECT COUNT(*) FROM information_schema.columns
            WHERE table_schema=current_schema() AND table_name='article_ai_results'
              AND column_name IN ('input_origin','input_json','input_sha256','input_block_reason')"
        }
    };
    assert_eq!(count(db, sql).await, if upgraded { 4 } else { 0 });
}

async fn assert_refused(db: &StoragePool) {
    let err = downgrade(db).await.expect_err("unsafe downgrade");
    assert!(
        matches!(&err, MigrateError::ExecuteMigration(_, 14))
            && err.to_string().contains("unfinished"),
        "{err}"
    );
    assert_schema(db, true).await;
    // A guard must not discard a request, its definition, or its failed first attempt.
    assert_eq!(count(db, "SELECT COUNT(*) FROM article_ai_results r
        JOIN ai_backfill_definitions d ON d.prompt_version=r.prompt_version
        JOIN ai_backfill_attempts a ON a.ai_result_id=r.id
        WHERE r.id=102 AND r.input_origin='pinned' AND r.input_json='{}' AND r.input_sha256='request'
          AND d.definition_json='{}' AND d.definition_sha256='definition'
          AND a.attempt_count=1 AND a.model_index=0 AND a.model_id='chosen'
          AND a.request_sha256='request' AND a.outcome='retryable'").await, 1);
}

// Exercise the actual send guard on both databases immediately after upgrade.
async fn verify_attempt_guard(db: &StoragePool) {
    let repo = ArticleAiResultRepo::new_with_storage(db.clone());
    let task = ClaimedAiResult {
        id: 102,
        article_id: 100,
        prompt_version: 202,
        output_schema_version: 100,
        model_id: "chosen".into(),
        input_origin: "pinned".into(),
        attempt_count: 2,
    };
    execute(
        db,
        "UPDATE article_ai_results SET state='running',attempt_count=2,
        lease_owner='worker',lease_expires_at='2026-10-01T01:00:00Z' WHERE id=102",
    )
    .await;
    let proof = repo.stored_input(task.id).await.unwrap();
    assert!(proof.has_attempts);
    let mut attempt = Attempt {
        proof: &proof,
        category_key: "ai",
        model_index: 0,
        model_id: "chosen",
        request_sha256: "request",
        min_importance_score: 80,
        clock: &|| time::macros::datetime!(2026-10-01 01:00 UTC),
        required_lease: std::time::Duration::from_secs(1),
    };
    assert!(
        repo.begin_attempt(&task, "worker", &attempt)
            .await
            .unwrap()
            .is_none()
    );
    attempt.clock = &|| time::macros::datetime!(2026-10-01 00:59:59 UTC);
    assert!(
        repo.begin_attempt(&task, "other", &attempt)
            .await
            .unwrap()
            .is_none()
    );
    attempt.request_sha256 = "wrong";
    assert!(matches!(
        repo.begin_attempt(&task, "worker", &attempt).await,
        Err(StorageError::Conflict { .. })
    ));
    attempt.request_sha256 = "request";
    // Advance the injected clock while admission is in progress. Even though
    // the initial WHERE predicate passed, the uncommitted hop must disappear.
    let sampled = std::sync::atomic::AtomicBool::new(false);
    let during_wait = || {
        if sampled.swap(true, std::sync::atomic::Ordering::SeqCst) {
            time::macros::datetime!(2026-10-01 01:00 UTC)
        } else {
            time::macros::datetime!(2026-10-01 00:59:59 UTC)
        }
    };
    attempt.clock = &during_wait;
    assert!(
        repo.begin_attempt(&task, "worker", &attempt)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM ai_backfill_attempts WHERE attempt_count=2"
        )
        .await,
        0
    );
    attempt.clock = &|| time::macros::datetime!(2026-10-01 00:59:59 UTC);
    assert!(
        repo.begin_attempt(&task, "worker", &attempt)
            .await
            .unwrap()
            .is_some()
    );
    repo.finish_attempt(&task, 0, "http_status").await.unwrap();
    attempt.model_index = 1;
    attempt.model_id = "fallback";
    attempt.request_sha256 = "second";
    execute(
        db,
        "UPDATE ai_backfill_definitions SET definition_json='changed' WHERE prompt_version=202",
    )
    .await;
    assert!(matches!(
        repo.begin_attempt(&task, "worker", &attempt).await,
        Err(StorageError::Conflict { .. })
    ));
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM ai_backfill_attempts WHERE attempt_count=2"
        )
        .await,
        1
    );
    execute(
        db,
        "UPDATE ai_backfill_definitions SET definition_json='{}' WHERE prompt_version=202",
    )
    .await;
    assert!(
        repo.begin_attempt(&task, "worker", &attempt)
            .await
            .unwrap()
            .is_some()
    );
    repo.finish_attempt(&task, 1, "succeeded").await.unwrap();
    // At 1 s the above attempts were admitted. One nanosecond less
    // must preserve a non-ambiguous receipt without calling the client.
    attempt.clock = &|| time::macros::datetime!(2026-10-01 00:59:59.000000001 UTC);
    attempt.model_index = 2;
    attempt.model_id = "next";
    attempt.request_sha256 = "third";
    assert!(
        repo.begin_attempt(&task, "worker", &attempt)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM ai_backfill_attempts WHERE ai_result_id=102
        AND attempt_count=2 AND model_index=2 AND outcome='not_sent' AND request_sha256='third'"
        )
        .await,
        1
    );
}

async fn verify_0014(db: &StoragePool) {
    assert_schema(db, false).await;
    execute(db, include_str!("fixtures/v0.7.1/business.sql")).await;
    execute(
        db,
        "INSERT INTO rule_versions(id,kind,version_tag,description,payload_sha256,status)
        VALUES (201,'prompt','historical','old','old-hash','pending'),
               (202,'prompt','experiment','new','new-hash','pending');
        INSERT INTO article_ai_results(id,article_id,prompt_version,output_schema_version,model_id)
        VALUES (101,100,201,100,'historical')",
    )
    .await;

    upgrade(db).await;
    assert_schema(db, true).await;
    let legacy = "SELECT COUNT(*) FROM article_ai_results WHERE input_origin='legacy'
        AND input_json IS NULL AND input_sha256 IS NULL AND input_block_reason IS NULL";
    assert_eq!(count(db, legacy).await, 2);
    execute(
        db,
        "INSERT INTO ai_backfill_definitions(prompt_version,definition_json,definition_sha256)
        VALUES (202,'{}','definition');
        INSERT INTO article_ai_results(id,article_id,prompt_version,output_schema_version,model_id,
                                       input_origin,input_json,input_sha256,attempt_count)
        VALUES (102,100,202,100,'chosen','pinned','{}','request',1),
               (103,100,100,100,'ordinary','live',NULL,NULL,0);
        INSERT INTO ai_backfill_attempts(ai_result_id,attempt_count,model_index,model_id,
                                         request_sha256,min_importance_score,outcome)
        VALUES (102,1,0,'chosen','request',70,'retryable')",
    )
    .await;
    upgrade(db).await;
    assert_refused(db).await;
    verify_attempt_guard(db).await;
    assert_refused(db).await;
    execute(db, "UPDATE article_ai_results SET state='succeeded',summary='kept',effective_model_id='fallback',
        lease_owner=NULL,lease_expires_at=NULL
        WHERE id=102;
        UPDATE article_ai_results SET input_block_reason='missing template' WHERE id=101").await;
    assert_refused(db).await;
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM article_ai_results WHERE id=101
        AND input_block_reason='missing template' AND state='pending'"
        )
        .await,
        1
    );

    // Pending live work and an unblocked legacy row are safe for an older client.
    execute(
        db,
        "UPDATE article_ai_results SET input_block_reason=NULL WHERE id=101",
    )
    .await;
    downgrade(db).await.unwrap();
    assert_schema(db, false).await;
    let preserved = "SELECT COUNT(*) FROM article_ai_results
        WHERE (id=100 AND state='succeeded' AND summary='Legacy summary')
           OR (id=101 AND state='pending' AND model_id='historical')
           OR (id=102 AND state='succeeded' AND summary='kept' AND effective_model_id='fallback')
           OR (id=103 AND state='pending' AND model_id='ordinary')";
    assert_eq!(count(db, preserved).await, 4);
    upgrade(db).await;
    assert_schema(db, true).await;
    assert_eq!(count(db, preserved).await, 4);
    assert_eq!(count(db, legacy).await, 4);
    assert_eq!(
        count(db, "SELECT COUNT(*) FROM ai_backfill_attempts").await,
        0
    );
    assert_eq!(
        count(db, "SELECT COUNT(*) FROM ai_backfill_definitions").await,
        0
    );
}

#[tokio::test]
async fn sqlite_0014_guards_incomplete_backfills_and_preserves_results() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("../../migrations/sqlite")
        .run_to(13, &pool)
        .await
        .unwrap();
    verify_0014(&StoragePool::Sqlite(pool.clone())).await;
    assert!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "requires Docker PostgreSQL fixture"]
async fn pg_0014_guards_incomplete_backfills_and_preserves_results() {
    let ctx = common::pg::make_pg_test_pool().await;
    downgrade(ctx.storage_pool()).await.unwrap();
    verify_0014(ctx.storage_pool()).await;
    ctx.cleanup().await;
}

async fn screening_down(db: &StoragePool) -> Result<(), MigrateError> {
    match db {
        StoragePool::Sqlite(p) => sqlx::migrate!("../../migrations/sqlite").undo(p, 14).await,
        StoragePool::Postgres(p) => {
            let mut conn = p.acquire().await.unwrap();
            let result = sqlx::migrate!("../../migrations/postgres")
                .undo(&mut *conn, 14)
                .await;
            conn.close().await.unwrap();
            result
        }
    }
}
async fn screening_up(db: &StoragePool) {
    match db {
        StoragePool::Sqlite(p) => {
            sqlx::migrate!("../../migrations/sqlite")
                .run_to(15, p)
                .await
        }
        StoragePool::Postgres(p) => {
            sqlx::migrate!("../../migrations/postgres")
                .run_to(15, p)
                .await
        }
    }
    .unwrap();
}

async fn verify_screening_retention(db: &StoragePool) {
    screening_down(db).await.unwrap();
    assert!(!table_exists(db, "screening_outcomes").await.unwrap());
    screening_up(db).await;
    execute(db, include_str!("fixtures/v0.7.1/business.sql")).await;
    execute(db,"INSERT INTO screening_outcomes(article_id,category_key,source_key,route_name,action,
        workflow,mode,verdict,reason,policy_version,execution_key,rule_fingerprint,created_at)
        VALUES(100,'ai','source','papers','gate','jev_gate','enforce','skip','rejectable','fixture',
        'jev:fixture','0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',CURRENT_TIMESTAMP)").await;
    // A 0015 installation may already contain decisions. Preserve the sole
    // known reason without guessing causes that were overwritten.
    rss_ai_news_storage::run_migrations(db).await.unwrap();
    assert_eq!(count(db,"SELECT COUNT(*) FROM screening_outcomes WHERE evidence_reason IS NULL AND approval_status IS NULL AND quota_status IS NULL AND reason='rejectable'").await,1);
    let error = screening_down(db).await.unwrap_err();
    assert!(
        matches!(error, MigrateError::ExecuteMigration(_, 15)),
        "{error:?}"
    );
    assert_eq!(
        applied_migration_versions(db)
            .await
            .unwrap()
            .last()
            .copied(),
        Some(15)
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM screening_outcomes WHERE article_id=100 AND verdict='skip'"
        )
        .await,
        1
    );
    rss_ai_news_storage::run_migrations(db).await.unwrap();
    // Exercise the 0016 guard with a fully populated row in this isolated fixture.
    execute(db,"UPDATE screening_outcomes SET evidence_reason='rejectable', approval_status='approved', quota_status='not_applicable' WHERE article_id=100").await;
    let err = screening_down(db).await.unwrap_err();
    assert!(
        matches!(err, MigrateError::ExecuteMigration(_, 16)),
        "{err:?}"
    );
    assert_eq!(count(db,"SELECT COUNT(*) FROM screening_outcomes WHERE evidence_reason='rejectable' AND approval_status='approved' AND quota_status='not_applicable'").await,1);
}
#[tokio::test]
async fn sqlite_0015_preserves_first_screen_evidence_on_downgrade() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let db = StoragePool::Sqlite(pool);
    screening_up(&db).await;
    verify_screening_retention(&db).await;
}
#[tokio::test]
#[ignore = "requires Docker PostgreSQL fixture"]
async fn pg_0015_preserves_first_screen_evidence_on_downgrade() {
    let ctx = common::pg::make_pg_test_pool().await;
    verify_screening_retention(ctx.storage_pool()).await;
    ctx.cleanup().await;
}
