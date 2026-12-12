//! [`PublishRecordRepository`] trait 实装。
//!
//! W11-P3-C-4：所有方法按 backend `match` 分发到 sqlite_*/pg_* 私有 helper；
//! SQL 跨方言完全等价（const 集中在 [`super::publish_record_sql`]）；claim
//! 路径在 PG 加 `FOR UPDATE SKIP LOCKED`（§6.4 契约）。

use async_trait::async_trait;
use sqlx::{PgPool, Postgres, QueryBuilder, Sqlite, SqlitePool};
use time::OffsetDateTime;

use crate::{ClaimRequest, ReleaseFailureOutcome, StorageError, StoragePool};

use super::{
    publish_artifact::{
        self, NewRenderArtifact, StoredRenderArtifact, StoredRenderArtifactMetadata,
    },
    publish_record::{
        AbsentConfirmation, AuthorizeOutcome, ClaimedPublishRecord, ConfirmFoundOutcome,
        FailedUnknownRecord, LocalPathHolder, LocalStoreCommit, LocalStoreOutcome,
        MAX_RECORDS_PER_WRITE_CHECK, MAX_UNVERIFIED_CANDIDATES, NewPublishRecord,
        PENDING_WRITE_NOTE, PendingRename, PublishAdvanceExtras, PublishRecord, PublishRecordRepo,
        PublishRecordRepository, PublishState, PublishTimestampField, RecordedPendingRename,
        SettleCandidate, SettleConfirmation, SettleScope, TerminalAdvanceOutcome,
        TerminalAdvanceStatus, UnverifiedWriteUpdate, WriteAuthorization, is_git_blob_id,
        parse_candidates,
    },
    publish_record_sql::{
        ADVANCE_LOCAL_SQL, ADVANCE_REMOTE_SQL, ADVANCE_SNAPSHOT_SQL,
        AUTHORIZE_OWNED_RECORDS_PREFIX_SQL, CLEAR_PENDING_RENAME_SQL, COMMIT_LOCAL_STORE_SQL,
        COUNT_PENDING_RENAMES_PG_SQL, COUNT_PENDING_RENAMES_SQLITE_SQL, COUNT_SETTLE_LEGACY_PG_SQL,
        COUNT_SETTLE_LEGACY_SQLITE_SQL, FIND_LOCAL_PATH_HOLDER_SQL,
        FIND_REMOTE_DESTINATION_HOLDER_PG_SQL, FIND_REMOTE_DESTINATION_HOLDER_SQLITE_SQL,
        LATEST_LOCAL_STORE_PG_SQL, LATEST_LOCAL_STORE_SQLITE_SQL, LEGACY_ADVANCE_RENDERED_SQL,
        LIST_ALL_PENDING_RENAMES_PG_SQL, LIST_ALL_PENDING_RENAMES_SQLITE_SQL,
        LIST_FAILED_UNKNOWN_PG_SQL, LIST_FAILED_UNKNOWN_SQL, LIST_PENDING_RENAMES_PG_SQL,
        LIST_PENDING_RENAMES_SQLITE_SQL, LIST_SETTLE_CANDIDATES_PG_SQL,
        LIST_SETTLE_CANDIDATES_SQLITE_SQL, LIST_SETTLE_LEGACY_PG_SQL,
        LIST_SETTLE_LEGACY_SQLITE_SQL, LIST_SETTLE_SKIPPED_PG_SQL, LIST_SETTLE_SKIPPED_SQLITE_SQL,
        LOCK_LOCAL_PATH_PG_SQL, LOCK_REMOTE_DESTINATION_PG_SQL, PROMOTE_ARTICLE_PUBLISHED_SQL,
        PROMOTE_ARTICLES_PUBLISHED_BATCH_PG_SQL, RECLAIM_PUBLISH_LEASES_SQL,
        RECLAIM_PUBLISH_LEASES_SQLITE_SQL, RECORD_AUTHORIZED_WRITE_SQL, RELEASE_DEFERRED_RETRY_SQL,
        RELEASE_EMPTY_SNAPSHOT_SQL, RELEASE_FREEZE_CONFLICT_SQL, RELEASE_OWNERSHIP_CONFLICT_SQL,
        RELEASE_PERMANENT_FAILURE_SQL, RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL,
        SELECT_CANDIDATES_SQL, SELECT_PUBLISH_RECORD_BY_ID,
        SELECT_PUBLISH_RECORD_BY_IDEMPOTENCY_KEY, SET_LOCAL_STORED_AT_SQL,
        SET_READ_COMMITTED_PG_SQL, SET_SYNCHRONOUS_COMMIT_PG_SQL, SETTLE_ABSENT_PG_SQL,
        SETTLE_ABSENT_SQLITE_SQL, SETTLE_FOUND_PG_SQL, SETTLE_FOUND_SQLITE_SQL,
        SETTLE_LOCK_ARTICLES_PG_SQL, SETTLE_PROMOTE_ARTICLES_SQL,
        TERMINALIZE_EXHAUSTED_PUBLISH_SQL, TERMINALIZE_EXHAUSTED_PUBLISH_SQLITE_SQL,
        TOUCH_SETTLE_ATTEMPT_PG_SQL, TOUCH_SETTLE_ATTEMPT_SQLITE_SQL, claim_pending_in_category_pg,
        claim_pending_in_category_sqlite, claim_publish_pg, claim_publish_sqlite,
        sqlite_lease_cutoff, sqlite_stored_deadline,
    },
};

/// The `(clear, remove)` binds of an [`UnverifiedWriteUpdate`] (see the R6
/// section of `publish_record_sql.rs`).
fn update_binds(update: UnverifiedWriteUpdate<'_>) -> (bool, Option<&str>) {
    match update {
        UnverifiedWriteUpdate::Keep => (false, None),
        UnverifiedWriteUpdate::Remove(blob_sha) => (false, Some(blob_sha)),
        UnverifiedWriteUpdate::Clear => (true, None),
    }
}

/// A caller asked for something this repository refuses to write (a write
/// check over too many records, a malformed candidate): nothing is written.
fn refused_write_check(reason: String) -> StorageError {
    StorageError::Integrity {
        table: "publish_records".to_string(),
        reference: reason,
    }
}

fn check_record_count(count: usize) -> Result<(), StorageError> {
    if count > MAX_RECORDS_PER_WRITE_CHECK {
        return Err(refused_write_check(format!(
            "{count} records in one write check; at most {MAX_RECORDS_PER_WRITE_CHECK}"
        )));
    }
    Ok(())
}

/// A member of an authorisation with its destination folded to ASCII lower
/// case (R5-8); `receipt_target` is also the PostgreSQL lock key (R5-7).
struct FoldedMember<'a> {
    member: WriteAuthorization<'a>,
    path: String,
    target_identity: String,
    receipt_target: String,
}

impl<'a> FoldedMember<'a> {
    fn new(member: WriteAuthorization<'a>) -> Self {
        Self {
            member,
            path: member.path.to_ascii_lowercase(),
            target_identity: member.target_identity.to_ascii_lowercase(),
            receipt_target: member.receipt_target.to_ascii_lowercase(),
        }
    }
}

/// Validates an authorisation's members (count cap, distinct ids, a path,
/// blob ids that fit the comma-separated set) and folds them.
fn fold_members<'a>(
    members: &[WriteAuthorization<'a>],
) -> Result<Vec<FoldedMember<'a>>, StorageError> {
    check_record_count(members.len())?;
    let mut ids = std::collections::BTreeSet::new();
    for member in members {
        if !ids.insert(member.id) {
            return Err(refused_write_check(format!(
                "record {} named twice in one write authorization",
                member.id
            )));
        }
        if member.path.is_empty() || !is_git_blob_id(member.blob_sha) {
            return Err(refused_write_check(format!(
                "record {}: a write authorization needs a path and a git blob id \
                 (40 lowercase hex digits)",
                member.id
            )));
        }
    }
    Ok(members.iter().copied().map(FoldedMember::new).collect())
}

/// The candidate set after adding `member`'s blob to the stored one
/// (`Ok(Err(_))` = refused, nothing to write). A record keeps one path while
/// it holds candidates (R5-4); a member aimed elsewhere is an error.
fn next_candidates(
    member: &WriteAuthorization<'_>,
    stored_path: Option<&str>,
    stored: Option<&str>,
) -> Result<Result<String, AuthorizeOutcome>, StorageError> {
    let mut candidates = parse_candidates(stored);
    if !candidates.is_empty() && stored_path != Some(member.path) {
        return Err(refused_write_check(format!(
            "record {} holds unsettled writes at {}, not {}",
            member.id,
            stored_path.unwrap_or("no path"),
            member.path
        )));
    }
    if !candidates.iter().any(|blob| blob == member.blob_sha) {
        if candidates.len() >= MAX_UNVERIFIED_CANDIDATES {
            return Ok(Err(AuthorizeOutcome::CandidatesFull {
                record_id: member.id,
            }));
        }
        candidates.push(member.blob_sha.to_string());
    }
    Ok(Ok(candidates.join(",")))
}

/// The holder query `$sql` bound for folded member `$member` (both dialects
/// bind the same parameters).
macro_rules! holder_query {
    ($sql:expr, $member:expr, $exact:expr) => {
        sqlx::query_scalar::<_, i64>($sql)
            .bind($member.member.id)
            .bind($member.member.category_key)
            .bind($member.path.as_str())
            .bind($member.target_identity.as_str())
            .bind($member.receipt_target.as_str())
            .bind($exact)
    };
}

fn advance_sql(field: PublishTimestampField) -> &'static str {
    match field {
        PublishTimestampField::SnapshotFrozenAt => ADVANCE_SNAPSHOT_SQL,
        PublishTimestampField::RenderedAt => LEGACY_ADVANCE_RENDERED_SQL,
        PublishTimestampField::LocalStoredAt => ADVANCE_LOCAL_SQL,
        PublishTimestampField::RemotePublishedAt => ADVANCE_REMOTE_SQL,
    }
}

#[async_trait]
impl PublishRecordRepository for PublishRecordRepo {
    async fn create_if_new(&self, item: &NewPublishRecord) -> Result<Option<i64>, StorageError> {
        publish_artifact::create(self.storage_pool(), item, None).await
    }

    async fn create_if_new_with_inputs(
        &self,
        item: &NewPublishRecord,
        inputs: &str,
    ) -> Result<Option<i64>, StorageError> {
        publish_artifact::create(self.storage_pool(), item, Some(inputs)).await
    }
    async fn frozen_inputs(&self, id: i64) -> Result<Option<String>, StorageError> {
        publish_artifact::inputs(self.storage_pool(), id).await
    }
    async fn rendered_artifact_metadata(
        &self,
        id: i64,
    ) -> Result<Option<StoredRenderArtifactMetadata>, StorageError> {
        publish_artifact::metadata(self.storage_pool(), id).await
    }
    async fn rendered_artifact(
        &self,
        id: i64,
    ) -> Result<Option<StoredRenderArtifact>, StorageError> {
        publish_artifact::load(self.storage_pool(), id).await
    }
    async fn commit_rendered_artifact(
        &self,
        id: i64,
        owner: &str,
        now: OffsetDateTime,
        artifact: &NewRenderArtifact<'_>,
    ) -> Result<bool, StorageError> {
        publish_artifact::commit(self.storage_pool(), id, owner, now, artifact).await
    }
    async fn find_by_id(&self, id: i64) -> Result<Option<PublishRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_find_by_id(p, id).await,
            StoragePool::Postgres(p) => pg_find_by_id(p, id).await,
        }
    }

    async fn find_by_idempotency_key(
        &self,
        key: &str,
    ) -> Result<Option<PublishRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_find_by_idempotency_key(p, key).await,
            StoragePool::Postgres(p) => pg_find_by_idempotency_key(p, key).await,
        }
    }

    async fn claim_pending_for_freeze(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => claim_publish_sqlite(p, request, "pending").await,
            StoragePool::Postgres(p) => claim_publish_pg(p, request, "pending").await,
        }
    }

    async fn claim_pending_for_freeze_in_category(
        &self,
        request: &ClaimRequest,
        category_key: &str,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                claim_pending_in_category_sqlite(p, request, category_key).await
            }
            StoragePool::Postgres(p) => {
                claim_pending_in_category_pg(p, request, category_key).await
            }
        }
    }

    async fn claim_frozen_for_render(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => claim_publish_sqlite(p, request, "snapshot_frozen").await,
            StoragePool::Postgres(p) => claim_publish_pg(p, request, "snapshot_frozen").await,
        }
    }

    async fn claim_rendered_for_local_store(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => claim_publish_sqlite(p, request, "rendered").await,
            StoragePool::Postgres(p) => claim_publish_pg(p, request, "rendered").await,
        }
    }

    async fn claim_local_for_remote_publish(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => claim_publish_sqlite(p, request, "stored_local").await,
            StoragePool::Postgres(p) => claim_publish_pg(p, request, "stored_local").await,
        }
    }

    async fn claim_local_for_remote_publish_by_ids(
        &self,
        request: &ClaimRequest,
        ids: &[i64],
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        self.claim_publish_by_ids(request, PublishState::StoredLocal, ids)
            .await
    }

    async fn claim_publish_by_ids(
        &self,
        request: &ClaimRequest,
        state: PublishState,
        ids: &[i64],
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlite_claim_by_ids(p, request, state.as_str(), ids, None).await
            }
            StoragePool::Postgres(p) => {
                pg_claim_by_ids(p, request, state.as_str(), ids, None).await
            }
        }
    }

    async fn claim_pending_for_freeze_by_id_in_category(
        &self,
        request: &ClaimRequest,
        id: i64,
        category_key: &str,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
        let state = PublishState::Pending.as_str();
        let category = Some(category_key);
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_claim_by_ids(p, request, state, &[id], category).await,
            StoragePool::Postgres(p) => pg_claim_by_ids(p, request, state, &[id], category).await,
        }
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
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlite_release_advance(p, id, owner, from, to, timestamp_field, now, extras).await
            }
            StoragePool::Postgres(p) => {
                pg_release_advance(p, id, owner, from, to, timestamp_field, now, extras).await
            }
        }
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
        let release = RetryableRelease {
            id,
            owner,
            error,
            kind,
            max_attempts,
            retry_not_before,
            now,
        };
        // Nothing in flight: the candidate set is cleared.
        let update = UnverifiedWriteUpdate::Clear;
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_release_retryable_failure(p, release, update).await,
            StoragePool::Postgres(p) => pg_release_retryable_failure(p, release, update).await,
        }
    }

    async fn release_empty_snapshot(
        &self,
        id: i64,
        owner: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(RELEASE_EMPTY_SNAPSHOT_SQL)
                .bind(now)
                .bind(id)
                .bind(owner)
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
            StoragePool::Postgres(p) => sqlx::query(RELEASE_EMPTY_SNAPSHOT_SQL)
                .bind(now)
                .bind(id)
                .bind(owner)
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
        }
        .map_err(StorageError::from)?;
        Ok(affected == 1)
    }

    async fn release_freeze_conflict(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(RELEASE_FREEZE_CONFLICT_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
            StoragePool::Postgres(p) => sqlx::query(RELEASE_FREEZE_CONFLICT_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
        };
        Ok(affected == 1)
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
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(RELEASE_OWNERSHIP_CONFLICT_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .bind(state.as_str())
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
            StoragePool::Postgres(p) => sqlx::query(RELEASE_OWNERSHIP_CONFLICT_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .bind(state.as_str())
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
        };
        Ok(affected == 1)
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
        let (clear, remove) = update_binds(unverified_write);
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(RELEASE_DEFERRED_RETRY_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .bind(state.as_str())
                // Rounded up like every SQLite deadline: never claimable early.
                .bind(retry_not_before.map(sqlite_stored_deadline))
                .bind(clear)
                .bind(remove)
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
            StoragePool::Postgres(p) => sqlx::query(RELEASE_DEFERRED_RETRY_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .bind(state.as_str())
                .bind(retry_not_before)
                .bind(clear)
                .bind(remove)
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
        };
        Ok(affected == 1)
    }

    async fn authorize_remote_write(
        &self,
        owner: &str,
        members: &[WriteAuthorization<'_>],
        now: OffsetDateTime,
    ) -> Result<AuthorizeOutcome, StorageError> {
        self.authorize_remote_write_guarded(owner, members, now, false)
            .await
    }

    async fn authorize_remote_write_exact(
        &self,
        owner: &str,
        members: &[WriteAuthorization<'_>],
        now: OffsetDateTime,
    ) -> Result<AuthorizeOutcome, StorageError> {
        self.authorize_remote_write_guarded(owner, members, now, true)
            .await
    }

    async fn find_remote_destination_holder(
        &self,
        member: &WriteAuthorization<'_>,
    ) -> Result<Option<i64>, StorageError> {
        self.find_remote_destination_holder_guarded(member, false)
            .await
    }

    async fn find_remote_destination_holder_exact(
        &self,
        member: &WriteAuthorization<'_>,
    ) -> Result<Option<i64>, StorageError> {
        self.find_remote_destination_holder_guarded(member, true)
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
        let release = RetryableRelease {
            id,
            owner,
            error,
            kind,
            max_attempts,
            retry_not_before,
            now,
        };
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlite_release_retryable_failure(p, release, unverified_write).await
            }
            StoragePool::Postgres(p) => {
                pg_release_retryable_failure(p, release, unverified_write).await
            }
        }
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
        let (clear, remove) = update_binds(unverified_write);
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(RELEASE_PERMANENT_FAILURE_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .bind(clear)
                .bind(remove)
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
            StoragePool::Postgres(p) => sqlx::query(RELEASE_PERMANENT_FAILURE_SQL)
                .bind(error)
                .bind(kind)
                .bind(now)
                .bind(id)
                .bind(owner)
                .bind(clear)
                .bind(remove)
                .execute(p)
                .await
                .map_err(StorageError::from)?
                .rows_affected(),
        };
        Ok(affected == 1)
    }

    async fn list_settle_candidates(
        &self,
        scope: &SettleScope<'_>,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_as::<_, SettleCandidate>(LIST_SETTLE_CANDIDATES_SQLITE_SQL)
                    .bind(scope.category_key)
                    .bind(super::sqlite_publish_since(scope.window_since))
                    .bind(super::sqlite_publish_until(scope.window_until))
                    .bind(scope.target_identity)
                    .bind(sqlite_lease_cutoff(scope.now))
                    .bind(i64::from(limit))
                    .fetch_all(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_as::<_, SettleCandidate>(LIST_SETTLE_CANDIDATES_PG_SQL)
                    .bind(scope.category_key)
                    .bind(scope.window_since)
                    .bind(scope.window_until)
                    .bind(scope.target_identity)
                    .bind(scope.now)
                    .bind(i64::from(limit))
                    .fetch_all(p)
                    .await
            }
        }
        .map_err(StorageError::from)
    }

    async fn list_settle_legacy(
        &self,
        scope: &SettleScope<'_>,
        after_id: i64,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_as::<_, SettleCandidate>(LIST_SETTLE_LEGACY_SQLITE_SQL)
                    .bind(scope.category_key)
                    .bind(super::sqlite_publish_since(scope.window_since))
                    .bind(super::sqlite_publish_until(scope.window_until))
                    .bind(scope.target_identity)
                    .bind(sqlite_lease_cutoff(scope.now))
                    .bind(i64::from(limit))
                    .bind(after_id)
                    .fetch_all(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_as::<_, SettleCandidate>(LIST_SETTLE_LEGACY_PG_SQL)
                    .bind(scope.category_key)
                    .bind(scope.window_since)
                    .bind(scope.window_until)
                    .bind(scope.target_identity)
                    .bind(scope.now)
                    .bind(i64::from(limit))
                    .bind(after_id)
                    .fetch_all(p)
                    .await
            }
        }
        .map_err(StorageError::from)
    }

    async fn count_settle_legacy(
        &self,
        scope: &SettleScope<'_>,
        after_id: i64,
    ) -> Result<u64, StorageError> {
        let count = match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_scalar::<_, i64>(COUNT_SETTLE_LEGACY_SQLITE_SQL)
                    .bind(scope.category_key)
                    .bind(super::sqlite_publish_since(scope.window_since))
                    .bind(super::sqlite_publish_until(scope.window_until))
                    .bind(scope.target_identity)
                    .bind(sqlite_lease_cutoff(scope.now))
                    .bind(after_id)
                    .fetch_one(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_scalar::<_, i64>(COUNT_SETTLE_LEGACY_PG_SQL)
                    .bind(scope.category_key)
                    .bind(scope.window_since)
                    .bind(scope.window_until)
                    .bind(scope.target_identity)
                    .bind(scope.now)
                    .bind(after_id)
                    .fetch_one(p)
                    .await
            }
        }
        .map_err(StorageError::from)?;
        Ok(u64::try_from(count).unwrap_or_default())
    }

    async fn commit_local_store(
        &self,
        commit: &LocalStoreCommit<'_>,
    ) -> Result<LocalStoreOutcome, StorageError> {
        self.commit_local_store_guarded(commit, false).await
    }

    async fn commit_local_store_exact(
        &self,
        commit: &LocalStoreCommit<'_>,
    ) -> Result<LocalStoreOutcome, StorageError> {
        self.commit_local_store_guarded(commit, true).await
    }

    async fn lock_local_install(
        &self,
        id: i64,
        temp: &str,
        path: &str,
    ) -> Result<super::LocalInstallDecision, StorageError> {
        super::publish_local_install::lock(self.storage_pool(), id, temp, path).await
    }

    async fn list_pending_renames(
        &self,
        committed_before: OffsetDateTime,
        limit: u32,
    ) -> Result<Vec<PendingRename>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_as::<_, PendingRename>(LIST_PENDING_RENAMES_SQLITE_SQL)
                    .bind(sqlite_lease_cutoff(committed_before))
                    .bind(i64::from(limit))
                    .fetch_all(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_as::<_, PendingRename>(LIST_PENDING_RENAMES_PG_SQL)
                    .bind(committed_before)
                    .bind(i64::from(limit))
                    .fetch_all(p)
                    .await
            }
        }
        .map_err(StorageError::from)
    }

    async fn list_all_pending_renames(&self) -> Result<Vec<RecordedPendingRename>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_as::<_, RecordedPendingRename>(LIST_ALL_PENDING_RENAMES_SQLITE_SQL)
                    .fetch_all(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_as::<_, RecordedPendingRename>(LIST_ALL_PENDING_RENAMES_PG_SQL)
                    .fetch_all(p)
                    .await
            }
        }
        .map_err(StorageError::from)
    }

    async fn clear_pending_rename(&self, id: i64, temp_path: &str) -> Result<bool, StorageError> {
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(CLEAR_PENDING_RENAME_SQL)
                .bind(id)
                .bind(temp_path)
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
            StoragePool::Postgres(p) => sqlx::query(CLEAR_PENDING_RENAME_SQL)
                .bind(id)
                .bind(temp_path)
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
        }
        .map_err(StorageError::from)?;
        Ok(affected == 1)
    }

    async fn count_pending_renames(
        &self,
        committed_before: OffsetDateTime,
    ) -> Result<u64, StorageError> {
        let count: i64 = match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_scalar(COUNT_PENDING_RENAMES_SQLITE_SQL)
                    .bind(sqlite_lease_cutoff(committed_before))
                    .fetch_one(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_scalar(COUNT_PENDING_RENAMES_PG_SQL)
                    .bind(committed_before)
                    .fetch_one(p)
                    .await
            }
        }
        .map_err(StorageError::from)?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    async fn list_settle_skipped(
        &self,
        scope: &SettleScope<'_>,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError> {
        self.list_settle_by(
            LIST_SETTLE_SKIPPED_SQLITE_SQL,
            LIST_SETTLE_SKIPPED_PG_SQL,
            scope,
            limit,
        )
        .await
    }

    async fn list_failed_unknown(
        &self,
        category_key: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<Vec<FailedUnknownRecord>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_as::<_, FailedUnknownRecord>(LIST_FAILED_UNKNOWN_SQL)
                    .bind(category_key)
                    .bind(sqlite_lease_cutoff(now))
                    .fetch_all(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_as::<_, FailedUnknownRecord>(LIST_FAILED_UNKNOWN_PG_SQL)
                    .bind(category_key)
                    .bind(now)
                    .fetch_all(p)
                    .await
            }
        }
        .map_err(StorageError::from)
    }

    async fn find_failed_unknown(
        &self,
        id: i64,
        now: OffsetDateTime,
    ) -> Result<Option<FailedUnknownRecord>, StorageError> {
        use super::publish_record_sql::{
            FIND_FAILED_UNKNOWN_PG_SQL, FIND_FAILED_UNKNOWN_SQLITE_SQL,
        };
        Ok(match self.storage_pool() {
            StoragePool::Sqlite(pool) => {
                sqlx::query_as(FIND_FAILED_UNKNOWN_SQLITE_SQL)
                    .bind(id)
                    .bind(sqlite_lease_cutoff(now))
                    .fetch_optional(pool)
                    .await?
            }
            StoragePool::Postgres(pool) => {
                sqlx::query_as(FIND_FAILED_UNKNOWN_PG_SQL)
                    .bind(id)
                    .bind(now)
                    .fetch_optional(pool)
                    .await?
            }
        })
    }

    async fn confirm_settle_found(
        &self,
        confirmation: &SettleConfirmation<'_>,
    ) -> Result<ConfirmFoundOutcome, StorageError> {
        let destination = FoldedMember::new(WriteAuthorization {
            id: confirmation.id,
            ..confirmation.destination
        });
        let found = FoundSettle {
            id: confirmation.id,
            category_key: confirmation.category_key,
            receipt: confirmation.receipt,
            note: confirmation.note,
            row_version: confirmation.row_version,
            now: confirmation.now,
            destination: Some(&destination),
        };
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_settle_found(p, &found).await,
            StoragePool::Postgres(p) => pg_settle_found(p, &found).await,
        }
    }

    async fn settle_found(
        &self,
        id: i64,
        category_key: &str,
        receipt: &PublishAdvanceExtras,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        let found = FoundSettle {
            id,
            category_key: Some(category_key),
            receipt,
            note: None,
            row_version: None,
            now,
            destination: None,
        };
        let outcome = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_settle_found(p, &found).await,
            StoragePool::Postgres(p) => pg_settle_found(p, &found).await,
        }?;
        Ok(outcome == ConfirmFoundOutcome::Settled)
    }

    async fn confirm_settle_absent(
        &self,
        absent: &AbsentConfirmation<'_>,
    ) -> Result<bool, StorageError> {
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(SETTLE_ABSENT_SQLITE_SQL)
                .bind(absent.now)
                .bind(absent.id)
                .bind(absent.category_key)
                .bind(sqlite_lease_cutoff(absent.now))
                .bind(absent.note)
                .bind(absent.row_version)
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
            StoragePool::Postgres(p) => sqlx::query(SETTLE_ABSENT_PG_SQL)
                .bind(absent.now)
                .bind(absent.id)
                .bind(absent.category_key)
                .bind(absent.now)
                .bind(absent.note)
                .bind(absent.row_version)
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
        }
        .map_err(StorageError::from)?;
        Ok(affected == 1)
    }

    async fn touch_settle_attempt(
        &self,
        id: i64,
        now: OffsetDateTime,
        retry_not_before: Option<OffsetDateTime>,
    ) -> Result<bool, StorageError> {
        let affected = match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlx::query(TOUCH_SETTLE_ATTEMPT_SQLITE_SQL)
                .bind(now)
                .bind(id)
                .bind(retry_not_before.map(sqlite_stored_deadline))
                .bind(sqlite_lease_cutoff(now))
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
            StoragePool::Postgres(p) => sqlx::query(TOUCH_SETTLE_ATTEMPT_PG_SQL)
                .bind(now)
                .bind(id)
                .bind(retry_not_before)
                .bind(now)
                .execute(p)
                .await
                .map(|result| result.rows_affected()),
        }
        .map_err(StorageError::from)?;
        Ok(affected == 1)
    }

    async fn reclaim_expired_leases(&self, now: OffsetDateTime) -> Result<u64, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_reclaim_expired_leases(p, now).await,
            StoragePool::Postgres(p) => pg_reclaim_expired_leases(p, now).await,
        }
    }

    async fn retire_stale_snapshots(
        &self,
        category: &str,
        timezone: &str,
        today: &str,
        cutoff: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Vec<i64>, StorageError> {
        use super::publish_record_sql::{RETIRE_PG, RETIRE_SQLITE};
        macro_rules! retire {
            ($pool:expr, $sql:expr, $as_of:expr) => {
                sqlx::query_scalar::<_, i64>($sql)
                    .bind(category)
                    .bind(timezone)
                    .bind(today)
                    .bind(cutoff)
                    .bind($as_of)
                    .fetch_all($pool)
                    .await?
            };
        }
        let mut ids = match &self.pool {
            StoragePool::Sqlite(pool) => {
                // Retry deadlines round up on write. Comparing to a rounded-up
                // julianday(now) could retire a still-scheduled retry early.
                let now = sqlite_lease_cutoff(now);
                retire!(pool, RETIRE_SQLITE, now)
            }
            StoragePool::Postgres(pool) => retire!(pool, RETIRE_PG, now),
        };
        ids.sort_unstable();
        Ok(ids)
    }
    async fn terminalize_exhausted(
        &self,
        max_attempts: u32,
        now: OffsetDateTime,
    ) -> Result<u64, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_terminalize_exhausted(p, max_attempts, now).await,
            StoragePool::Postgres(p) => pg_terminalize_exhausted(p, max_attempts, now).await,
        }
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
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlite_release_terminal_advance(
                    p,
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
            StoragePool::Postgres(p) => {
                pg_release_terminal_advance(
                    p,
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
    }
}

impl PublishRecordRepo {
    async fn find_remote_destination_holder_guarded(
        &self,
        member: &WriteAuthorization<'_>,
        exact: bool,
    ) -> Result<Option<i64>, StorageError> {
        let member = FoldedMember::new(*member);
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                holder_query!(FIND_REMOTE_DESTINATION_HOLDER_SQLITE_SQL, member, exact)
                    .fetch_optional(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                holder_query!(FIND_REMOTE_DESTINATION_HOLDER_PG_SQL, member, exact)
                    .fetch_optional(p)
                    .await
            }
        }
        .map_err(StorageError::from)
    }

    async fn commit_local_store_guarded(
        &self,
        commit: &LocalStoreCommit<'_>,
        exact: bool,
    ) -> Result<LocalStoreOutcome, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => sqlite_commit_local_store(p, commit, exact).await,
            StoragePool::Postgres(p) => pg_commit_local_store(p, commit, exact).await,
        }
    }

    async fn authorize_remote_write_guarded(
        &self,
        owner: &str,
        members: &[WriteAuthorization<'_>],
        now: OffsetDateTime,
        exact: bool,
    ) -> Result<AuthorizeOutcome, StorageError> {
        let members = fold_members(members)?;
        if members.is_empty() {
            return Ok(AuthorizeOutcome::Authorized);
        }
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlite_authorize_remote_write(p, owner, &members, now, exact).await
            }
            StoragePool::Postgres(p) => {
                pg_authorize_remote_write(p, owner, &members, now, exact).await
            }
        }
    }

    /// A settle list bound as `$1` category, `$2` / `$3` window, `$4` target
    /// identity, `$5` now (SQLite: the lease cutoff), `$6` limit.
    async fn list_settle_by(
        &self,
        sqlite_sql: &'static str,
        pg_sql: &'static str,
        scope: &SettleScope<'_>,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError> {
        match self.storage_pool() {
            StoragePool::Sqlite(p) => {
                sqlx::query_as::<_, SettleCandidate>(sqlite_sql)
                    .bind(scope.category_key)
                    .bind(super::sqlite_publish_since(scope.window_since))
                    .bind(super::sqlite_publish_until(scope.window_until))
                    .bind(scope.target_identity)
                    .bind(sqlite_lease_cutoff(scope.now))
                    .bind(i64::from(limit))
                    .fetch_all(p)
                    .await
            }
            StoragePool::Postgres(p) => {
                sqlx::query_as::<_, SettleCandidate>(pg_sql)
                    .bind(scope.category_key)
                    .bind(scope.window_since)
                    .bind(scope.window_until)
                    .bind(scope.target_identity)
                    .bind(scope.now)
                    .bind(i64::from(limit))
                    .fetch_all(p)
                    .await
            }
        }
        .map_err(StorageError::from)
    }
}

// ── SQLite helper ──────────────────────────────────────────────

async fn sqlite_find_by_id(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<PublishRecord>, StorageError> {
    sqlx::query_as::<_, PublishRecord>(SELECT_PUBLISH_RECORD_BY_ID)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(StorageError::from)
}

async fn sqlite_find_by_idempotency_key(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<PublishRecord>, StorageError> {
    sqlx::query_as::<_, PublishRecord>(SELECT_PUBLISH_RECORD_BY_IDEMPOTENCY_KEY)
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(StorageError::from)
}

#[allow(clippy::too_many_arguments)]
async fn sqlite_release_advance(
    pool: &SqlitePool,
    id: i64,
    owner: &str,
    from: PublishState,
    to: PublishState,
    timestamp_field: PublishTimestampField,
    now: OffsetDateTime,
    extras: PublishAdvanceExtras,
) -> Result<bool, StorageError> {
    let result = sqlx::query(advance_sql(timestamp_field))
        .bind(to.as_str())
        .bind(now)
        .bind(&extras.local_path)
        .bind(&extras.remote_target)
        .bind(&extras.commit_sha)
        .bind(now)
        .bind(id)
        .bind(owner)
        .bind(from.as_str())
        .execute(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(result.rows_affected() == 1)
}

/// Arguments of a retryable release (both dialects bind them in SQL order).
struct RetryableRelease<'a> {
    id: i64,
    owner: &'a str,
    error: &'a str,
    kind: &'a str,
    max_attempts: u32,
    retry_not_before: Option<OffsetDateTime>,
    now: OffsetDateTime,
}

/// SQLite: the owner-guarded UPDATE over every member is the transaction's
/// first statement and takes the database write lock (the freeze convention,
/// ADR 0012 §2), so a concurrent authorisation of the same destination waits
/// for this transaction and then sees its record.
async fn sqlite_authorize_remote_write(
    pool: &SqlitePool,
    owner: &str,
    members: &[FoldedMember<'_>],
    now: OffsetDateTime,
    exact: bool,
) -> Result<AuthorizeOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let mut owned = QueryBuilder::<Sqlite>::new(AUTHORIZE_OWNED_RECORDS_PREFIX_SQL);
    owned
        .push_bind(now)
        .push(" WHERE lease_owner = ")
        .push_bind(owner)
        .push(" AND state = 'stored_local' AND id IN (");
    {
        let mut separated = owned.separated(", ");
        for member in members {
            separated.push_bind(member.member.id);
        }
    }
    owned.push(")");
    let held = owned
        .build()
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?
        .rows_affected();
    if usize::try_from(held).ok() != Some(members.len()) {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(AuthorizeOutcome::LeaseLost);
    }
    for member in members {
        let holder = holder_query!(FIND_REMOTE_DESTINATION_HOLDER_SQLITE_SQL, member, exact)
            .fetch_optional(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        if let Some(holder_id) = holder {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(AuthorizeOutcome::HeldBy {
                record_id: member.member.id,
                holder_id,
            });
        }
        let (stored_path, stored) =
            sqlx::query_as::<_, (Option<String>, Option<String>)>(SELECT_CANDIDATES_SQL)
                .bind(member.member.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(StorageError::from)?;
        let candidates =
            match next_candidates(&member.member, stored_path.as_deref(), stored.as_deref())? {
                Ok(candidates) => candidates,
                Err(refused) => {
                    tx.rollback().await.map_err(StorageError::from)?;
                    return Ok(refused);
                }
            };
        let recorded = sqlx::query(RECORD_AUTHORIZED_WRITE_SQL)
            .bind(PENDING_WRITE_NOTE)
            .bind(member.member.path)
            .bind(candidates)
            .bind(now)
            .bind(member.member.id)
            .bind(owner)
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?
            .rows_affected();
        if recorded != 1 {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(AuthorizeOutcome::LeaseLost);
        }
    }
    tx.commit().await.map_err(StorageError::from)?;
    Ok(AuthorizeOutcome::Authorized)
}

/// A found settle: by the settle itself (`destination` = `None`) or an
/// operator's confirmation (the destination re-checked for holders, the
/// row version it was prepared against compared, R9 Q1).
struct FoundSettle<'a> {
    id: i64,
    category_key: Option<&'a str>,
    receipt: &'a PublishAdvanceExtras,
    note: Option<&'a str>,
    row_version: Option<&'a str>,
    now: OffsetDateTime,
    destination: Option<&'a FoldedMember<'a>>,
}

/// R9 Q7 (PostgreSQL): the commit time of a local store of a path, `now`
/// sampled under the path's lock: max(`now`, the latest other store of the
/// path + 1 ms). The stores of one path are serialised by that lock, so the
/// commit order is the order of these times (`timestamptz` keeps
/// microseconds).
fn ordered_commit_time(
    now: OffsetDateTime,
    latest_other: Option<OffsetDateTime>,
) -> OffsetDateTime {
    match latest_other {
        Some(latest) => now.max(latest + time::Duration::milliseconds(1)),
        None => now,
    }
}

/// The Unix epoch in julian-day milliseconds (julian day 2440587.5).
const UNIX_EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;

/// R10-1 (SQLite): the commit time of a local store of a path, `now`
/// sampled once the write lock is held: max(`now` truncated to whole
/// milliseconds, the latest other store of the path + 1 ms), in integer
/// julian-day milliseconds — the quantisation SQLite's `julianday` compares
/// (`latest_julian_ms`, from [`LATEST_LOCAL_STORE_SQLITE_SQL`]). A time with
/// whole milliseconds is read back by `julianday` exactly, so it is strictly
/// after the latest store whatever digits that one was stored with (a
/// sub-millisecond fraction rounded up, a fraction above .999 capped).
fn sqlite_commit_time(
    now: OffsetDateTime,
    latest_julian_ms: Option<i64>,
) -> Result<OffsetDateTime, StorageError> {
    let out_of_range = || StorageError::Corruption("local_stored_at out of range".to_string());
    let now_ms = i64::try_from(now.unix_timestamp_nanos().div_euclid(1_000_000))
        .map_err(|_| out_of_range())?;
    let julian = now_ms + UNIX_EPOCH_JULIAN_MS;
    let julian = match latest_julian_ms {
        Some(latest) => julian.max(latest.checked_add(1).ok_or_else(out_of_range)?),
        None => julian,
    };
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(julian - UNIX_EPOCH_JULIAN_MS) * 1_000_000)
        .map_err(|_| out_of_range())
}

/// SQLite: the guarded record UPDATE first (it takes the write lock), then,
/// for an operator's confirmation, the holder check of `destination` (a
/// holder rolls everything back), then the snapshot's articles that are
/// still `ready_for_publish`.
async fn sqlite_settle_found(
    pool: &SqlitePool,
    found: &FoundSettle<'_>,
) -> Result<ConfirmFoundOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let settled = sqlx::query(SETTLE_FOUND_SQLITE_SQL)
        .bind(found.now)
        .bind(&found.receipt.local_path)
        .bind(&found.receipt.remote_target)
        .bind(&found.receipt.commit_sha)
        .bind(found.id)
        .bind(found.category_key)
        .bind(found.note)
        .bind(sqlite_lease_cutoff(found.now))
        .bind(found.row_version)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?
        .rows_affected();
    if settled != 1 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(ConfirmFoundOutcome::NotFailedUnknown);
    }
    if let Some(destination) = found.destination
        && let Some(holder_id) = holder_query!(
            FIND_REMOTE_DESTINATION_HOLDER_SQLITE_SQL,
            destination,
            false
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(StorageError::from)?
    {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(ConfirmFoundOutcome::HeldBy { holder_id });
    }
    sqlx::query(SETTLE_PROMOTE_ARTICLES_SQL)
        .bind(found.now)
        .bind(found.id)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(ConfirmFoundOutcome::Settled)
}

/// SQLite: the advancing UPDATE first (it takes the write lock, so two local
/// stores of one path serialise), then the holder check (a holder rolls the
/// advance back), then the articles of a terminal local publish.
async fn sqlite_commit_local_store(
    pool: &SqlitePool,
    commit: &LocalStoreCommit<'_>,
    exact: bool,
) -> Result<LocalStoreOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let advanced = sqlx::query(COMMIT_LOCAL_STORE_SQL)
        .bind(commit.to.as_str())
        .bind(commit.now)
        .bind(commit.local_path)
        .bind(&commit.extras.remote_target)
        .bind(&commit.extras.commit_sha)
        .bind(commit.now)
        .bind(commit.id)
        .bind(commit.owner)
        .bind(commit.pending_rename)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?
        .rows_affected();
    if advanced != 1 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(LocalStoreOutcome::PublishRecordConflict);
    }
    // R10-1: timed here, with the write lock held, in SQLite's own
    // millisecond quantisation.
    let latest_julian_ms: Option<i64> = sqlx::query_scalar(LATEST_LOCAL_STORE_SQLITE_SQL)
        .bind(commit.local_path)
        .bind(commit.id)
        .fetch_one(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    let stored_at = sqlite_commit_time(OffsetDateTime::now_utc(), latest_julian_ms)?;
    sqlx::query(SET_LOCAL_STORED_AT_SQL)
        .bind(stored_at)
        .bind(commit.id)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    let holder = sqlx::query_as::<_, LocalPathHolder>(FIND_LOCAL_PATH_HOLDER_SQL)
        .bind(commit.local_path)
        .bind(commit.category_key)
        .bind(commit.id)
        .bind(exact)
        .fetch_optional(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    if let Some(holder) = holder {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(LocalStoreOutcome::HeldBy(holder));
    }
    for &article_id in &commit.promote_article_ids {
        let promoted = sqlx::query(PROMOTE_ARTICLE_PUBLISHED_SQL)
            .bind(commit.now)
            .bind(article_id)
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?
            .rows_affected();
        if promoted != 1 {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(LocalStoreOutcome::ArticleStateConflict { article_id });
        }
    }
    tx.commit().await.map_err(StorageError::from)?;
    Ok(LocalStoreOutcome::Committed)
}

async fn sqlite_release_retryable_failure(
    pool: &SqlitePool,
    release: RetryableRelease<'_>,
    update: UnverifiedWriteUpdate<'_>,
) -> Result<ReleaseFailureOutcome, StorageError> {
    let (clear, remove) = update_binds(update);
    let state = sqlx::query_scalar::<_, String>(RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL)
        .bind(i64::from(release.max_attempts))
        .bind(release.error)
        .bind(release.kind)
        .bind(release.now)
        .bind(release.id)
        .bind(release.owner)
        // Written rounded up to a whole millisecond and compared by
        // julianday against a rounded-down now: never claimable early.
        .bind(release.retry_not_before.map(sqlite_stored_deadline))
        .bind(clear)
        .bind(remove)
        .fetch_optional(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(ReleaseFailureOutcome {
        released: state.is_some(),
        exhausted: state.as_deref() == Some("failed"),
    })
}

async fn sqlite_reclaim_expired_leases(
    pool: &SqlitePool,
    now: OffsetDateTime,
) -> Result<u64, StorageError> {
    let result = sqlx::query(RECLAIM_PUBLISH_LEASES_SQLITE_SQL)
        .bind(now)
        .bind(sqlite_lease_cutoff(now))
        .execute(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(result.rows_affected())
}

async fn sqlite_terminalize_exhausted(
    pool: &SqlitePool,
    max_attempts: u32,
    now: OffsetDateTime,
) -> Result<u64, StorageError> {
    let result = sqlx::query(TERMINALIZE_EXHAUSTED_PUBLISH_SQLITE_SQL)
        .bind(now)
        .bind(i64::from(max_attempts))
        .bind(sqlite_lease_cutoff(now))
        .execute(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(result.rows_affected())
}

/// `category_key`: `Some` additionally requires the record's category
/// (R3F-S15).
async fn sqlite_claim_by_ids(
    pool: &SqlitePool,
    request: &ClaimRequest,
    state: &str,
    ids: &[i64],
    category_key: Option<&str>,
) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
    let mut builder = QueryBuilder::<Sqlite>::new("UPDATE publish_records SET lease_owner = ");
    let cutoff = sqlite_lease_cutoff(request.now);
    builder
        .push_bind(&request.owner)
        .push(", lease_expires_at = ")
        .push_bind(sqlite_stored_deadline(request.lease_expires_at))
        .push(", attempt_count = attempt_count + 1, stage_attempt_count = stage_attempt_count + 1, updated_at = ")
        .push_bind(request.now)
        .push(" WHERE state = ")
        .push_bind(state)
        .push(" AND id IN (");
    {
        let mut separated = builder.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
    }
    // Instant-correct lease expiry (see publish_record_sql.rs).
    builder
        .push(
            ") AND (lease_expires_at IS NULL OR COALESCE(julianday(lease_expires_at) < julianday(",
        )
        .push_bind(cutoff)
        .push("), lease_expires_at < ")
        .push_bind(cutoff)
        // Rate-limit wait (R1-P-S12), instant-correct like the lease.
        .push(
            ")) AND (next_attempt_at IS NULL OR COALESCE(julianday(next_attempt_at) <= julianday(",
        )
        .push_bind(cutoff)
        .push("), next_attempt_at <= ")
        .push_bind(cutoff)
        .push(")) AND stage_attempt_count < ")
        .push_bind(i64::from(request.max_attempts));
    if let Some(category_key) = category_key {
        builder.push(" AND category_key = ").push_bind(category_key);
    }
    builder
        .push(" RETURNING id, idempotency_key, category_key, report_date, target_timezone, ")
        .push("render_version, selection_policy_version, state, remote_target, attempt_count, rendered_at, last_error_kind, unverified_write_path, unverified_write_blob_shas");

    builder
        .build_query_as::<ClaimedPublishRecord>()
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

#[allow(clippy::too_many_arguments)]
async fn sqlite_release_terminal_advance(
    pool: &SqlitePool,
    id: i64,
    owner: &str,
    from: PublishState,
    to: PublishState,
    timestamp_field: PublishTimestampField,
    promote_article_ids: Vec<i64>,
    extras: PublishAdvanceExtras,
    now: OffsetDateTime,
) -> Result<TerminalAdvanceOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let result = sqlx::query(advance_sql(timestamp_field))
        .bind(to.as_str())
        .bind(now)
        .bind(&extras.local_path)
        .bind(&extras.remote_target)
        .bind(&extras.commit_sha)
        .bind(now)
        .bind(id)
        .bind(owner)
        .bind(from.as_str())
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    if result.rows_affected() != 1 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(TerminalAdvanceOutcome {
            status: TerminalAdvanceStatus::PublishRecordConflict,
        });
    }

    for article_id in promote_article_ids {
        let result = sqlx::query(PROMOTE_ARTICLE_PUBLISHED_SQL)
            .bind(now)
            .bind(article_id)
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        if result.rows_affected() != 1 {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(TerminalAdvanceOutcome {
                status: TerminalAdvanceStatus::ArticleStateConflict { article_id },
            });
        }
    }

    tx.commit().await.map_err(StorageError::from)?;
    Ok(TerminalAdvanceOutcome {
        status: TerminalAdvanceStatus::Advanced,
    })
}

// ── PostgreSQL helper（W11-P3-C-4） ─────────────────────────────

async fn pg_find_by_id(pool: &PgPool, id: i64) -> Result<Option<PublishRecord>, StorageError> {
    sqlx::query_as::<_, PublishRecord>(SELECT_PUBLISH_RECORD_BY_ID)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(StorageError::from)
}

async fn pg_find_by_idempotency_key(
    pool: &PgPool,
    key: &str,
) -> Result<Option<PublishRecord>, StorageError> {
    sqlx::query_as::<_, PublishRecord>(SELECT_PUBLISH_RECORD_BY_IDEMPOTENCY_KEY)
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(StorageError::from)
}

#[allow(clippy::too_many_arguments)]
async fn pg_release_advance(
    pool: &PgPool,
    id: i64,
    owner: &str,
    from: PublishState,
    to: PublishState,
    timestamp_field: PublishTimestampField,
    now: OffsetDateTime,
    extras: PublishAdvanceExtras,
) -> Result<bool, StorageError> {
    let result = sqlx::query(advance_sql(timestamp_field))
        .bind(to.as_str())
        .bind(now)
        .bind(&extras.local_path)
        .bind(&extras.remote_target)
        .bind(&extras.commit_sha)
        .bind(now)
        .bind(id)
        .bind(owner)
        .bind(from.as_str())
        .execute(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(result.rows_affected() == 1)
}

async fn pg_release_retryable_failure(
    pool: &PgPool,
    release: RetryableRelease<'_>,
    update: UnverifiedWriteUpdate<'_>,
) -> Result<ReleaseFailureOutcome, StorageError> {
    let (clear, remove) = update_binds(update);
    let state = sqlx::query_scalar::<_, String>(RELEASE_PUBLISH_RETRYABLE_FAILURE_SQL)
        .bind(i64::from(release.max_attempts))
        .bind(release.error)
        .bind(release.kind)
        .bind(release.now)
        .bind(release.id)
        .bind(release.owner)
        .bind(release.retry_not_before)
        .bind(clear)
        .bind(remove)
        .fetch_optional(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(ReleaseFailureOutcome {
        released: state.is_some(),
        exhausted: state.as_deref() == Some("failed"),
    })
}

/// PostgreSQL: a row lock on the members serialises nothing between two
/// records, so each destination itself is locked (transaction-scoped
/// advisory locks on the folded receipts, taken in sorted order so two
/// batches never deadlock). READ COMMITTED, set explicitly as in freeze,
/// makes the holder query after the locks see whatever the previous holder
/// committed. The owner-guarded UPDATE then locks the member rows.
async fn pg_authorize_remote_write(
    pool: &PgPool,
    owner: &str,
    members: &[FoldedMember<'_>],
    now: OffsetDateTime,
    exact: bool,
) -> Result<AuthorizeOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    sqlx::query(SET_READ_COMMITTED_PG_SQL)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    // R8 P7: the send follows this commit; it must not be lost to a server
    // crash whatever the default `synchronous_commit` is.
    sqlx::query(SET_SYNCHRONOUS_COMMIT_PG_SQL)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    let destinations = members
        .iter()
        .map(|member| member.receipt_target.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for destination in destinations {
        sqlx::query(LOCK_REMOTE_DESTINATION_PG_SQL)
            .bind(destination)
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?;
    }
    let mut owned = QueryBuilder::<Postgres>::new(AUTHORIZE_OWNED_RECORDS_PREFIX_SQL);
    owned
        .push_bind(now)
        .push(" WHERE lease_owner = ")
        .push_bind(owner)
        .push(" AND state = 'stored_local' AND id IN (");
    {
        let mut separated = owned.separated(", ");
        for member in members {
            separated.push_bind(member.member.id);
        }
    }
    owned.push(")");
    let held = owned
        .build()
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?
        .rows_affected();
    if usize::try_from(held).ok() != Some(members.len()) {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(AuthorizeOutcome::LeaseLost);
    }
    for member in members {
        let holder = holder_query!(FIND_REMOTE_DESTINATION_HOLDER_PG_SQL, member, exact)
            .fetch_optional(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        if let Some(holder_id) = holder {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(AuthorizeOutcome::HeldBy {
                record_id: member.member.id,
                holder_id,
            });
        }
        let (stored_path, stored) =
            sqlx::query_as::<_, (Option<String>, Option<String>)>(SELECT_CANDIDATES_SQL)
                .bind(member.member.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(StorageError::from)?;
        let candidates =
            match next_candidates(&member.member, stored_path.as_deref(), stored.as_deref())? {
                Ok(candidates) => candidates,
                Err(refused) => {
                    tx.rollback().await.map_err(StorageError::from)?;
                    return Ok(refused);
                }
            };
        let recorded = sqlx::query(RECORD_AUTHORIZED_WRITE_SQL)
            .bind(PENDING_WRITE_NOTE)
            .bind(member.member.path)
            .bind(candidates)
            .bind(now)
            .bind(member.member.id)
            .bind(owner)
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?
            .rows_affected();
        if recorded != 1 {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(AuthorizeOutcome::LeaseLost);
        }
    }
    tx.commit().await.map_err(StorageError::from)?;
    Ok(AuthorizeOutcome::Authorized)
}

/// PostgreSQL: READ COMMITTED as in freeze; for an operator's confirmation
/// the destination lock of the authorisation and its holder check (a holder
/// ends it, nothing written); the guarded record UPDATE, then the
/// snapshot's articles locked in id order (the freeze order) and the ones
/// still `ready_for_publish` promoted.
async fn pg_settle_found(
    pool: &PgPool,
    found: &FoundSettle<'_>,
) -> Result<ConfirmFoundOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    sqlx::query(SET_READ_COMMITTED_PG_SQL)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    if let Some(destination) = found.destination {
        sqlx::query(LOCK_REMOTE_DESTINATION_PG_SQL)
            .bind(destination.receipt_target.as_str())
            .execute(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        if let Some(holder_id) =
            holder_query!(FIND_REMOTE_DESTINATION_HOLDER_PG_SQL, destination, false)
                .fetch_optional(&mut *tx)
                .await
                .map_err(StorageError::from)?
        {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(ConfirmFoundOutcome::HeldBy { holder_id });
        }
    }
    let settled = sqlx::query(SETTLE_FOUND_PG_SQL)
        .bind(found.now)
        .bind(&found.receipt.local_path)
        .bind(&found.receipt.remote_target)
        .bind(&found.receipt.commit_sha)
        .bind(found.id)
        .bind(found.category_key)
        .bind(found.note)
        .bind(found.now)
        .bind(found.row_version)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?
        .rows_affected();
    if settled != 1 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(ConfirmFoundOutcome::NotFailedUnknown);
    }
    sqlx::query(SETTLE_LOCK_ARTICLES_PG_SQL)
        .bind(found.id)
        .fetch_all(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    sqlx::query(SETTLE_PROMOTE_ARTICLES_SQL)
        .bind(found.now)
        .bind(found.id)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(ConfirmFoundOutcome::Settled)
}

/// PostgreSQL: READ COMMITTED, a durable commit (the file is renamed into
/// place only after it, R8 P7) and a transaction-scoped advisory lock on the
/// path first, so two local stores of one path serialise and the second
/// sees the first; then the holder check, the advancing UPDATE and the
/// articles of a terminal local publish.
async fn pg_commit_local_store(
    pool: &PgPool,
    commit: &LocalStoreCommit<'_>,
    exact: bool,
) -> Result<LocalStoreOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    sqlx::query(SET_READ_COMMITTED_PG_SQL)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    sqlx::query(SET_SYNCHRONOUS_COMMIT_PG_SQL)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    sqlx::query(LOCK_LOCAL_PATH_PG_SQL)
        .bind(commit.local_path)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    let holder = sqlx::query_as::<_, LocalPathHolder>(FIND_LOCAL_PATH_HOLDER_SQL)
        .bind(commit.local_path)
        .bind(commit.category_key)
        .bind(commit.id)
        .bind(exact)
        .fetch_optional(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    if let Some(holder) = holder {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(LocalStoreOutcome::HeldBy(holder));
    }
    let latest_other: Option<OffsetDateTime> = sqlx::query_scalar(LATEST_LOCAL_STORE_PG_SQL)
        .bind(commit.local_path)
        .bind(commit.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    // R10-1: timed here, under the path's lock.
    let stored_at = ordered_commit_time(OffsetDateTime::now_utc(), latest_other);
    let advanced = sqlx::query(COMMIT_LOCAL_STORE_SQL)
        .bind(commit.to.as_str())
        .bind(stored_at)
        .bind(commit.local_path)
        .bind(&commit.extras.remote_target)
        .bind(&commit.extras.commit_sha)
        .bind(commit.now)
        .bind(commit.id)
        .bind(commit.owner)
        .bind(commit.pending_rename)
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?
        .rows_affected();
    if advanced != 1 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(LocalStoreOutcome::PublishRecordConflict);
    }
    if !commit.promote_article_ids.is_empty() {
        let promoted: Vec<i64> = sqlx::query_scalar(PROMOTE_ARTICLES_PUBLISHED_BATCH_PG_SQL)
            .bind(commit.now)
            .bind(&commit.promote_article_ids)
            .fetch_all(&mut *tx)
            .await
            .map_err(StorageError::from)?;
        if let Some(article_id) = commit
            .promote_article_ids
            .iter()
            .copied()
            .find(|article_id| !promoted.contains(article_id))
        {
            tx.rollback().await.map_err(StorageError::from)?;
            return Ok(LocalStoreOutcome::ArticleStateConflict { article_id });
        }
    }
    tx.commit().await.map_err(StorageError::from)?;
    Ok(LocalStoreOutcome::Committed)
}

async fn pg_reclaim_expired_leases(
    pool: &PgPool,
    now: OffsetDateTime,
) -> Result<u64, StorageError> {
    let result = sqlx::query(RECLAIM_PUBLISH_LEASES_SQL)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(result.rows_affected())
}

async fn pg_terminalize_exhausted(
    pool: &PgPool,
    max_attempts: u32,
    now: OffsetDateTime,
) -> Result<u64, StorageError> {
    let result = sqlx::query(TERMINALIZE_EXHAUSTED_PUBLISH_SQL)
        .bind(now)
        .bind(i64::from(max_attempts))
        .bind(now)
        .execute(pool)
        .await
        .map_err(StorageError::from)?;
    Ok(result.rows_affected())
}

/// PG claim by ids: same filters as [`sqlite_claim_by_ids`], but the candidate
/// rows are locked with `FOR UPDATE SKIP LOCKED` (like the global claim) so a
/// row held by another transaction is skipped instead of blocking this claim.
async fn pg_claim_by_ids(
    pool: &PgPool,
    request: &ClaimRequest,
    state: &str,
    ids: &[i64],
    category_key: Option<&str>,
) -> Result<Vec<ClaimedPublishRecord>, StorageError> {
    let mut builder = QueryBuilder::<Postgres>::new("UPDATE publish_records SET lease_owner = ");
    builder
        .push_bind(&request.owner)
        .push(", lease_expires_at = ")
        .push_bind(request.lease_expires_at)
        .push(", attempt_count = attempt_count + 1, stage_attempt_count = stage_attempt_count + 1, updated_at = ")
        .push_bind(request.now)
        .push(" WHERE id IN (SELECT id FROM publish_records WHERE state = ")
        .push_bind(state)
        .push(" AND id IN (");
    {
        let mut separated = builder.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
    }
    builder
        .push(") AND (lease_expires_at IS NULL OR lease_expires_at < ")
        .push_bind(request.now)
        .push(") AND (next_attempt_at IS NULL OR next_attempt_at <= ")
        .push_bind(request.now)
        .push(") AND stage_attempt_count < ")
        .push_bind(i64::from(request.max_attempts));
    if let Some(category_key) = category_key {
        builder.push(" AND category_key = ").push_bind(category_key);
    }
    builder
        .push(" ORDER BY id FOR UPDATE SKIP LOCKED)")
        .push(" RETURNING id, idempotency_key, category_key, report_date, target_timezone, ")
        .push("render_version, selection_policy_version, state, remote_target, attempt_count, rendered_at, last_error_kind, unverified_write_path, unverified_write_blob_shas");

    builder
        .build_query_as::<ClaimedPublishRecord>()
        .fetch_all(pool)
        .await
        .map_err(StorageError::from)
}

#[allow(clippy::too_many_arguments)]
async fn pg_release_terminal_advance(
    pool: &PgPool,
    id: i64,
    owner: &str,
    from: PublishState,
    to: PublishState,
    timestamp_field: PublishTimestampField,
    promote_article_ids: Vec<i64>,
    extras: PublishAdvanceExtras,
    now: OffsetDateTime,
) -> Result<TerminalAdvanceOutcome, StorageError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let result = sqlx::query(advance_sql(timestamp_field))
        .bind(to.as_str())
        .bind(now)
        .bind(&extras.local_path)
        .bind(&extras.remote_target)
        .bind(&extras.commit_sha)
        .bind(now)
        .bind(id)
        .bind(owner)
        .bind(from.as_str())
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    if result.rows_affected() != 1 {
        tx.rollback().await.map_err(StorageError::from)?;
        return Ok(TerminalAdvanceOutcome {
            status: TerminalAdvanceStatus::PublishRecordConflict,
        });
    }

    // codex P3-C 评审 LOW-1 修复：PG 批量 `id = ANY($2)` 替代 N+1 逐行 UPDATE，
    // 缩短大 batch 下事务时间与行锁持有窗口；RETURNING id 给冲突检测用。
    if !promote_article_ids.is_empty() {
        let promoted_ids: Vec<i64> = sqlx::query_scalar(PROMOTE_ARTICLES_PUBLISHED_BATCH_PG_SQL)
            .bind(now)
            .bind(&promote_article_ids)
            .fetch_all(&mut *tx)
            .await
            .map_err(StorageError::from)?;

        if promoted_ids.len() != promote_article_ids.len() {
            // 找出第一个未 promote 的 id（state != 'ready_for_publish' 或行已删）。
            // 保留 ArticleStateConflict 单 id 语义，与 SQLite 逐行实装一致。
            let promoted_set: std::collections::HashSet<i64> =
                promoted_ids.iter().copied().collect();
            let missing = promote_article_ids
                .iter()
                .copied()
                .find(|aid| !promoted_set.contains(aid));
            if let Some(article_id) = missing {
                tx.rollback().await.map_err(StorageError::from)?;
                return Ok(TerminalAdvanceOutcome {
                    status: TerminalAdvanceStatus::ArticleStateConflict { article_id },
                });
            }
        }
    }

    tx.commit().await.map_err(StorageError::from)?;
    Ok(TerminalAdvanceOutcome {
        status: TerminalAdvanceStatus::Advanced,
    })
}
