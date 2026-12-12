use super::publish_artifact::{
    NewRenderArtifact, StoredRenderArtifact, StoredRenderArtifactMetadata,
};
use async_trait::async_trait;
use sqlx::{FromRow, SqlitePool};
use time::OffsetDateTime;

use crate::{ClaimRequest, ReleaseFailureOutcome, StorageError, StoragePool};

#[derive(Debug, Clone)]
pub struct NewPublishRecord {
    pub idempotency_key: String,
    pub category_key: String,
    pub report_date: String,
    pub target_timezone: String,
    pub render_version: i64,
    pub selection_policy_version: i64,
    pub remote_target: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
pub struct PublishRecord {
    pub id: i64,
    pub idempotency_key: String,
    pub category_key: String,
    pub report_date: String,
    pub target_timezone: String,
    pub render_version: i64,
    pub selection_policy_version: i64,
    pub state: String,
    pub snapshot_frozen_at: Option<OffsetDateTime>,
    pub rendered_at: Option<OffsetDateTime>,
    pub local_stored_at: Option<OffsetDateTime>,
    pub remote_published_at: Option<OffsetDateTime>,
    pub local_path: Option<String>,
    pub local_pending_rename: Option<String>,
    pub remote_target: Option<String>,
    pub commit_sha: Option<String>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<OffsetDateTime>,
    pub attempt_count: i64,
    pub last_error: Option<String>,
    pub last_error_kind: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, FromRow)]
pub struct ClaimedPublishRecord {
    pub id: i64,
    pub idempotency_key: String,
    pub category_key: String,
    pub report_date: String,
    pub target_timezone: String,
    pub render_version: i64,
    pub selection_policy_version: i64,
    pub state: String,
    pub remote_target: Option<String>,
    pub attempt_count: i64,
    /// The timestamp fixed by the first render (rendered into
    /// `{generated_at}`); later stages re-render with it so stored, remote and
    /// rebuilt reports stay byte-identical. `None` before render.
    pub rendered_at: Option<OffsetDateTime>,
    /// The kind of the failure the record was last released with, as read
    /// by the claim. The remote stage uses it to recognise a record whose
    /// previous attempt ended `remote_write_unverified` (R4-1): that record's
    /// write may have landed, so its next attempt starts with a read-only
    /// HEAD check instead of a write.
    pub last_error_kind: Option<String>,
    /// R5-2: destination path of the writes in the candidate set
    /// (`unverified_write_blob_shas`); one path per record (R5-4).
    pub unverified_write_path: Option<String>,
    /// R6: the candidate set as stored — distinct git blob ids separated by
    /// commas, in the order the sends were authorised; read it with
    /// [`Self::unverified_candidates`].
    pub unverified_write_blob_shas: Option<String>,
    /// R8 D1: when the first candidate of the current set was authorised
    /// (the lower bound of the settle's history read). Read by the settle
    /// lists only (a claim leaves it `None`).
    #[sqlx(default)]
    pub unverified_write_authorized_at: Option<OffsetDateTime>,
}

impl ClaimedPublishRecord {
    /// R6: the git blob ids this record was cleared to send to
    /// [`Self::unverified_write_path`] whose landing is not settled, oldest
    /// first; empty when none. Only a send authorisation
    /// ([`PublishRecordRepository::authorize_remote_write`]) adds one.
    pub fn unverified_candidates(&self) -> Vec<String> {
        parse_candidates(self.unverified_write_blob_shas.as_deref())
    }
}

/// B2: a record of another category that already stored its report at a
/// local path.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct LocalPathHolder {
    pub id: i64,
    pub category_key: String,
}

/// R8 D2: the store_local commit of [`PublishRecordRepository::commit_local_store`]:
/// record `id`, held by `owner` in `rendered`, advances to `to`
/// (`PublishedLocal`, promoting `promote_article_ids`, or `StoredLocal`)
/// with `local_path` and the receipt in `extras`, and `pending_rename` =
/// the temp file that holds the report and is renamed to `local_path` after
/// the commit (`None` = the file is already in place). `now` is the
/// caller's clock (`updated_at`, the promoted articles). The record's
/// `local_stored_at` is not taken from it: the commit samples its own time
/// once the path's lock is held and stores max(that time, the path's latest
/// other store + 1 ms) — on SQLite in whole milliseconds, as `julianday`
/// compares them (R9 Q7 / R10-1: the order of the commits, which the
/// pending renames' `superseded` and the maintenance cutoff follow).
#[derive(Debug, Clone)]
pub struct LocalStoreCommit<'a> {
    pub id: i64,
    pub owner: &'a str,
    pub category_key: &'a str,
    pub local_path: &'a str,
    pub pending_rename: Option<&'a str>,
    pub to: PublishState,
    pub promote_article_ids: Vec<i64>,
    pub extras: PublishAdvanceExtras,
    pub now: OffsetDateTime,
}

/// Outcome of [`PublishRecordRepository::commit_local_store`]; anything but
/// `Committed` wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalStoreOutcome {
    Committed,
    /// B2: a record of another category already stored its report at the
    /// path.
    HeldBy(LocalPathHolder),
    /// The caller no longer holds the record in `rendered`.
    PublishRecordConflict,
    /// An article to promote is no longer `ready_for_publish`.
    ArticleStateConflict {
        article_id: i64,
    },
}

/// R8 D2: a local store that committed and whose temp file was not renamed
/// to `local_path` yet (a crash or a failed rename in between).
/// `superseded` = a later local store recorded the same path: its file is
/// newer, the temp file must not replace it.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct PendingRename {
    pub id: i64,
    pub category_key: String,
    pub local_path: String,
    #[sqlx(rename = "local_pending_rename")]
    pub temp_path: String,
    pub superseded: bool,
}

/// R11-4: a record whose `local_pending_rename` is set, whatever else it
/// holds (the final inventory of `publish-maintenance`). `local_path`
/// `None` = not recorded; `stored_at_valid` = `local_stored_at` is set and
/// readable as a time.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct RecordedPendingRename {
    pub id: i64,
    pub local_path: Option<String>,
    #[sqlx(rename = "local_pending_rename")]
    pub temp_path: String,
    pub stored_at_valid: bool,
}

/// R7 N4: which failed-unknown records one settle covers: those of
/// `category_key` whose snapshot holds an article with an entry time in the
/// run's selection window `[window_since, window_until]` (the comparison
/// selection makes). `now` is the clock a rate-limit wait is compared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleScope<'a> {
    pub category_key: &'a str,
    pub target_identity: &'a str,
    pub window_since: OffsetDateTime,
    pub window_until: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// R7 L3 / R8 P4: an unsettled write as `publish-audit` lists it: a
/// failed-unknown record, or a marked `stored_local` record with no live
/// lease (`state` tells them apart).
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct FailedUnknownRecord {
    pub id: i64,
    pub category_key: String,
    pub report_date: String,
    pub state: String,
    pub remote_target: Option<String>,
    pub local_stored_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    pub unverified_write_path: Option<String>,
    pub unverified_write_blob_shas: Option<String>,
    pub unverified_write_authorized_at: Option<OffsetDateTime>,
    /// R9 Q1: the row version a confirmation is prepared against (opaque;
    /// passed back unchanged as [`SettleConfirmation::row_version`] /
    /// [`AbsentConfirmation::row_version`]).
    pub row_version: String,
}

impl FailedUnknownRecord {
    /// The candidate set, oldest first; empty for a legacy record.
    pub fn unverified_candidates(&self) -> Vec<String> {
        parse_candidates(self.unverified_write_blob_shas.as_deref())
    }

    /// A record without a recorded write (R7 L1: what migration 0011
    /// quarantined): never settled automatically.
    pub fn is_legacy(&self) -> bool {
        self.unverified_write_path.is_none()
    }

    /// R8 P4: still `stored_local` (its attempt died with its lease), not
    /// failed-unknown.
    pub fn is_stored_local(&self) -> bool {
        self.state == "stored_local"
    }
}

/// R7 L3 / R8: an operator's confirmation that unsettled write `id`'s report
/// is at `destination` (path, receipt and target identity; the blob is
/// ignored), with `receipt` recorded. `category_key` = the record must be
/// of this category (R8 P6, `--category`); `note` = kept as `last_error`
/// (R8 P5: where it was confirmed and what it was initialised for).
/// `row_version` = the record must still be at this row version (R9 Q1:
/// the evidence was gathered against it; any claim, send authorisation or
/// release since changes it).
#[derive(Debug, Clone, Copy)]
pub struct SettleConfirmation<'a> {
    pub id: i64,
    pub category_key: Option<&'a str>,
    pub destination: WriteAuthorization<'a>,
    pub receipt: &'a PublishAdvanceExtras,
    pub note: Option<&'a str>,
    pub row_version: Option<&'a str>,
    pub now: OffsetDateTime,
}

/// R9 Q1 / Q10: an operator's `--absent` for unsettled write `id`, of
/// `category_key` when given, still at `row_version` when given, keeping
/// `note` (the decision's evidence) as `last_error`.
#[derive(Debug, Clone, Copy)]
pub struct AbsentConfirmation<'a> {
    pub id: i64,
    pub category_key: Option<&'a str>,
    pub row_version: Option<&'a str>,
    pub note: Option<&'a str>,
    pub now: OffsetDateTime,
}

/// Outcome of [`PublishRecordRepository::confirm_settle_found`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmFoundOutcome {
    /// Recorded as published at the destination.
    Settled,
    /// `holder_id` holds the destination (another record with an unsettled
    /// write there, or one of another category published there); nothing
    /// was written.
    HeldBy { holder_id: i64 },
    /// The record is no longer an unsettled write (of that category);
    /// nothing was written.
    NotFailedUnknown,
}

/// A settle candidate (B1): a failed-unknown record as
/// [`PublishRecordRepository::list_settle_candidates`] reads it. Same
/// projection as a claim, but nothing is leased.
pub type SettleCandidate = ClaimedPublishRecord;

/// Splits a stored candidate set; empty items are ignored.
pub(super) fn parse_candidates(stored: Option<&str>) -> Vec<String> {
    stored
        .unwrap_or_default()
        .split(',')
        .filter(|blob| !blob.is_empty())
        .map(str::to_string)
        .collect()
}

/// `last_error_kind` of a record whose remote write may have landed (the
/// recovery mark). Same value as the publish crate's
/// `REMOTE_WRITE_UNVERIFIED_KIND`; the SQL of this crate spells it out.
pub const UNVERIFIED_WRITE_MARK_KIND: &str = "remote_write_unverified";
/// `last_error_kind` the settle (B1) leaves on a failed-unknown record whose
/// earlier write it confirmed absent: the record no longer holds its
/// snapshot's articles.
pub const REMOTE_WRITE_ABSENT_KIND: &str = "remote_write_absent";
/// `last_error` an authorised send leaves until the attempt records how it
/// ended (R5-3).
pub const PENDING_WRITE_NOTE: &str =
    "github write intent recorded; whether it was sent and how it ended is not known yet";
/// Whether `blob_sha` has the shape of a git blob id: 40 lowercase hex
/// digits (R7 NICE). The authorisation refuses anything else, so a
/// candidate can always match what GitHub reports.
pub fn is_git_blob_id(blob_sha: &str) -> bool {
    blob_sha.len() == 40
        && blob_sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Largest candidate set a record may hold; an authorisation that would add
/// one more is refused ([`AuthorizeOutcome::CandidatesFull`]).
pub const MAX_UNVERIFIED_CANDIDATES: usize = 8;
/// Largest set of records one authorisation or ownership check may name
/// (keeps every statement far below SQLite's bound-variable limit; claims
/// are much smaller).
pub const MAX_RECORDS_PER_WRITE_CHECK: usize = 500;

/// R6: what a release does with the candidate set. Whatever it does, the
/// release persists [`UNVERIFIED_WRITE_MARK_KIND`] instead of the caller's
/// kind while the set is not empty afterwards, and clears the path once it
/// is empty (the final-kind rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiedWriteUpdate<'a> {
    /// Leave the set as it is: any write it names may still land.
    Keep,
    /// Remove this blob id: its single request was refused outright.
    Remove(&'a str),
    /// Empty the set: nothing of this attempt was sent and nothing earlier
    /// is unsettled.
    Clear,
}

/// R6: one record's send to check and record in
/// [`PublishRecordRepository::authorize_remote_write`]: the record, its
/// category and target identity (`publish_records.remote_target` at init),
/// the receipt a write at `path` would get, and the git blob id it sends.
/// Destinations compare with ASCII letters folded (R5-8). An empty
/// `target_identity` or `receipt_target` matches no holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteAuthorization<'a> {
    pub id: i64,
    pub category_key: &'a str,
    pub target_identity: &'a str,
    pub receipt_target: &'a str,
    pub path: &'a str,
    pub blob_sha: &'a str,
}

/// Outcome of [`PublishRecordRepository::authorize_remote_write`]; anything
/// but `Authorized` wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizeOutcome {
    /// Every member's blob is in its candidate set: send.
    Authorized,
    /// `owner` no longer holds every member in `stored_local`.
    LeaseLost,
    /// `holder_id`, a record of another category, holds member
    /// `record_id`'s destination (its write there is unsettled, or it is
    /// published there).
    HeldBy { record_id: i64, holder_id: i64 },
    /// Member `record_id` already holds [`MAX_UNVERIFIED_CANDIDATES`] other
    /// blobs.
    CandidatesFull { record_id: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishState {
    Pending,
    SnapshotFrozen,
    Rendered,
    StoredLocal,
    PublishedLocal,
    PublishedRemote,
    Failed,
}

impl PublishState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::SnapshotFrozen => "snapshot_frozen",
            Self::Rendered => "rendered",
            Self::StoredLocal => "stored_local",
            Self::PublishedLocal => "published_local",
            Self::PublishedRemote => "published_remote",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishTimestampField {
    SnapshotFrozenAt,
    RenderedAt,
    LocalStoredAt,
    RemotePublishedAt,
}

#[derive(Debug, Clone, Default)]
pub struct PublishAdvanceExtras {
    pub local_path: Option<String>,
    pub remote_target: Option<String>,
    pub commit_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalAdvanceStatus {
    Advanced,
    PublishRecordConflict,
    ArticleStateConflict { article_id: i64 },
}

#[derive(Debug, Clone)]
pub struct TerminalAdvanceOutcome {
    pub status: TerminalAdvanceStatus,
}

#[async_trait]
pub trait PublishRecordRepository: Send + Sync {
    async fn create_if_new(&self, item: &NewPublishRecord) -> Result<Option<i64>, StorageError>;
    /// Insert the new record and its immutable render inputs in one transaction.
    /// An existing idempotency key keeps its original inputs, including legacy absence.
    async fn create_if_new_with_inputs(
        &self,
        item: &NewPublishRecord,
        inputs: &str,
    ) -> Result<Option<i64>, StorageError>;
    async fn frozen_inputs(&self, id: i64) -> Result<Option<String>, StorageError>;
    /// Read only the path and digest, without materializing the report.
    async fn rendered_artifact_metadata(
        &self,
        id: i64,
    ) -> Result<Option<StoredRenderArtifactMetadata>, StorageError>;
    /// Read the single stored report and verify its SHA-256 digest.
    async fn rendered_artifact(
        &self,
        id: i64,
    ) -> Result<Option<StoredRenderArtifact>, StorageError>;
    /// Atomically seal the first report and advance the claimed frozen record.
    /// False means the owner, stage, or unrendered artifact precondition no longer holds.
    async fn commit_rendered_artifact(
        &self,
        id: i64,
        owner: &str,
        now: OffsetDateTime,
        artifact: &NewRenderArtifact<'_>,
    ) -> Result<bool, StorageError>;
    async fn find_by_id(&self, id: i64) -> Result<Option<PublishRecord>, StorageError>;
    async fn find_by_idempotency_key(
        &self,
        key: &str,
    ) -> Result<Option<PublishRecord>, StorageError>;
    async fn claim_pending_for_freeze(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    /// [`Self::claim_pending_for_freeze`] limited to records of
    /// `category_key` (R1-P-S15).
    async fn claim_pending_for_freeze_in_category(
        &self,
        request: &ClaimRequest,
        category_key: &str,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    async fn claim_frozen_for_render(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    async fn claim_rendered_for_local_store(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    async fn claim_local_for_remote_publish(
        &self,
        request: &ClaimRequest,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    async fn claim_publish_by_ids(
        &self,
        request: &ClaimRequest,
        state: PublishState,
        ids: &[i64],
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    /// R3F-S15: claims `pending` record `id` only if it belongs to
    /// `category_key` — the category is part of the claim's `WHERE`, so a
    /// mismatched call never claims (or charges) another category's record.
    async fn claim_pending_for_freeze_by_id_in_category(
        &self,
        request: &ClaimRequest,
        id: i64,
        category_key: &str,
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    async fn claim_local_for_remote_publish_by_ids(
        &self,
        request: &ClaimRequest,
        ids: &[i64],
    ) -> Result<Vec<ClaimedPublishRecord>, StorageError>;
    async fn release_advance(
        &self,
        id: i64,
        owner: &str,
        from: PublishState,
        to: PublishState,
        timestamp_field: PublishTimestampField,
        now: OffsetDateTime,
        extras: PublishAdvanceExtras,
    ) -> Result<bool, StorageError>;
    /// W15 §3 折叠：retryable 失败按 `stage_attempt_count >= max_attempts` 在 SQL 内
    /// 决定维持原阶段态 / 转 `failed`。`last_error*` 写真实底层错误。
    /// The candidate set is cleared ([`UnverifiedWriteUpdate::Clear`]): this
    /// release is for an attempt with nothing in flight.
    async fn release_retryable_failure(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        max_attempts: u32,
        now: OffsetDateTime,
    ) -> Result<ReleaseFailureOutcome, StorageError> {
        self.release_retryable_failure_until(id, owner, error, kind, max_attempts, None, now)
            .await
    }
    /// [`Self::release_retryable_failure`] that also persists the earliest
    /// time the record may be claimed again (`next_attempt_at`, R1-P-S12):
    /// `Some` after a rate limit, `None` clears any earlier wait. Clears the
    /// candidate set, like [`Self::release_retryable_failure`].
    #[allow(clippy::too_many_arguments)]
    async fn release_retryable_failure_until(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        max_attempts: u32,
        retry_not_before: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> Result<ReleaseFailureOutcome, StorageError>;
    /// Releases a `pending` record whose freeze found no candidates back to
    /// claimable `pending`, refunding the claim's attempt. Returns `false` when
    /// the lease was lost.
    async fn release_empty_snapshot(
        &self,
        id: i64,
        owner: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError>;
    /// Releases a `pending` record whose freeze lost an article (ownership or
    /// state conflict) back to claimable `pending`, refunding the claim.
    /// Returns `false` when the lease was lost.
    async fn release_freeze_conflict(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError>;
    /// Releases a record claimed in `state` whose snapshot shares an article
    /// with a winning snapshot (P-B1): lease cleared, claim refunded, state
    /// kept, `last_error*` set (the candidate set is kept, and with it the
    /// mark). Returns `false` when the lease was lost.
    async fn release_ownership_conflict(
        &self,
        id: i64,
        owner: &str,
        state: PublishState,
        error: &str,
        kind: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError>;
    /// Releases a remote attempt without charging the stage (R3F-B2 / S12):
    /// lease cleared, claim refunded on both counters, `state` kept,
    /// `last_error*` set and `next_attempt_at = retry_not_before` (`None`
    /// clears a wait; SQLite stores it rounded up to the millisecond like
    /// every deadline); `unverified_write` updates the candidate set (R6;
    /// the persisted kind follows the final-kind rule of
    /// [`UnverifiedWriteUpdate`]). Returns `false` when the lease was lost.
    #[allow(clippy::too_many_arguments)]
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
    ) -> Result<bool, StorageError>;
    /// R6: the send authorisation, asked right before a remote write goes
    /// out. One transaction (SQLite: the guarded UPDATE first takes the
    /// write lock; PostgreSQL: READ COMMITTED and a transaction-scoped
    /// advisory lock per folded destination, taken in sorted order):
    /// 1. `owner` holds every member in `stored_local` (one statement),
    ///    else [`AuthorizeOutcome::LeaseLost`];
    /// 2. per member, in order: no record of another category holds its
    ///    destination (one whose write there is unsettled — `stored_local`
    ///    or failed, marked, recorded at that path for the same target — or
    ///    one published there), else [`AuthorizeOutcome::HeldBy`]; then its
    ///    blob joins its candidate set (deduplicated; more than
    ///    [`MAX_UNVERIFIED_CANDIDATES`] → [`AuthorizeOutcome::CandidatesFull`])
    ///    with the path, the mark kind and [`PENDING_WRITE_NOTE`], lease and
    ///    counters kept. A member checked later sees the earlier members'
    ///    records.
    ///
    /// Anything but `Authorized` rolls the whole transaction back. More than
    /// [`MAX_RECORDS_PER_WRITE_CHECK`] members, a repeated id or a blob id
    /// that is not a git blob id ([`is_git_blob_id`]) is an error; no
    /// members is `Authorized` with nothing written. Every authorised member
    /// records this time as its latest authorisation (R7 N2).
    async fn authorize_remote_write(
        &self,
        owner: &str,
        members: &[WriteAuthorization<'_>],
        now: OffsetDateTime,
    ) -> Result<AuthorizeOutcome, StorageError>;
    /// Exact recovery also yields to a later same-category report at the
    /// destination. The decision uses the same locks as a normal write.
    async fn authorize_remote_write_exact(
        &self,
        owner: &str,
        members: &[WriteAuthorization<'_>],
        now: OffsetDateTime,
    ) -> Result<AuthorizeOutcome, StorageError>;
    /// R6: the holder check of [`Self::authorize_remote_write`] for one
    /// member, read-only (`blob_sha` is ignored): the lowest id of another
    /// category's record holding `member`'s destination. Lets a caller skip
    /// work for a held record; only the authorisation is authoritative.
    async fn find_remote_destination_holder(
        &self,
        member: &WriteAuthorization<'_>,
    ) -> Result<Option<i64>, StorageError>;
    /// The destination precheck for an exact recovery also considers a later
    /// same-category publication. Only the transactional send guard authorizes writes.
    async fn find_remote_destination_holder_exact(
        &self,
        member: &WriteAuthorization<'_>,
    ) -> Result<Option<i64>, StorageError>;
    /// R5-6: a charged retryable release (same budget fold as
    /// [`Self::release_retryable_failure_until`]) that applies
    /// `unverified_write` to the candidate set; the persisted kind follows
    /// the final-kind rule of [`UnverifiedWriteUpdate`].
    #[allow(clippy::too_many_arguments)]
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
    ) -> Result<ReleaseFailureOutcome, StorageError>;
    /// `failed`, with `unverified_write` applied to the candidate set; while
    /// the set is not empty afterwards the record is failed-unknown (the
    /// mark kind is persisted instead of `kind`) and keeps its snapshot's
    /// articles until the settle finds its report or an operator confirms
    /// the outcome with `publish-audit` (R8 D1).
    async fn release_permanent_failure(
        &self,
        id: i64,
        owner: &str,
        error: &str,
        kind: &str,
        unverified_write: UnverifiedWriteUpdate<'_>,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError>;
    /// B1: the in-scope unsettled writes (failed-unknown, or marked
    /// `stored_local` with no live lease at `scope.now`, R8 P4; R7 N4)
    /// initialised for `scope.target_identity` (exact) that hold a recorded
    /// write (path and candidates) and are not waiting out a rate limit
    /// (`next_attempt_at` after `scope.now`), least recently touched first
    /// (`updated_at`, then id), at most `limit`.
    async fn list_settle_candidates(
        &self,
        scope: &SettleScope<'_>,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError>;
    /// R7 L2 / R8 P10: the in-scope legacy records (failed-unknown without
    /// a recorded path) initialised for `scope.target_identity` with an id
    /// above `after_id` (a page): only an operator settles them. Lowest ids
    /// first, at most `limit`.
    async fn list_settle_legacy(
        &self,
        scope: &SettleScope<'_>,
        after_id: i64,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError>;
    /// R8 P10: how many in-scope legacy records (as
    /// [`Self::list_settle_legacy`]) have an id above `after_id`.
    async fn count_settle_legacy(
        &self,
        scope: &SettleScope<'_>,
        after_id: i64,
    ) -> Result<u64, StorageError>;
    /// B2 / R8 D2: store_local's commit, written after the report is in a
    /// temp file next to `commit.local_path` and before that file is
    /// renamed into place. One transaction: no record of a category other
    /// than `commit.category_key` holds the path (stored in any state,
    /// compared as spelled), then the record advances (guarded by owner and
    /// `rendered`) with the path and the pending rename recorded, and for
    /// `PublishedLocal` the articles are promoted. SQLite: the advancing
    /// UPDATE first (write lock); PostgreSQL: READ COMMITTED, a durable
    /// commit and a transaction-scoped advisory lock on the path first.
    async fn commit_local_store(
        &self,
        commit: &LocalStoreCommit<'_>,
    ) -> Result<LocalStoreOutcome, StorageError>;
    /// An exact recovery also refuses to replace a later record's report
    /// for the same category and path, under the local destination lock.
    async fn commit_local_store_exact(
        &self,
        commit: &LocalStoreCommit<'_>,
    ) -> Result<LocalStoreOutcome, StorageError>;
    /// Serialize the final install with stores at the same path. A current
    /// guard holds the transaction while the caller installs the local file.
    async fn lock_local_install(
        &self,
        id: i64,
        temp: &str,
        path: &str,
    ) -> Result<super::LocalInstallDecision, StorageError>;
    /// R8 D2: the local stores committed at or before `committed_before`
    /// whose temp file is still to be renamed, oldest first, at most
    /// `limit`.
    async fn list_pending_renames(
        &self,
        committed_before: OffsetDateTime,
        limit: u32,
    ) -> Result<Vec<PendingRename>, StorageError>;
    /// R11-4: every record with a pending rename, lowest ids first, with no
    /// other filter.
    async fn list_all_pending_renames(&self) -> Result<Vec<RecordedPendingRename>, StorageError>;
    /// R8 D2: record `id`'s temp file `temp_path` was renamed into place, or
    /// is gone. `false` = it no longer names that temp file.
    async fn clear_pending_rename(&self, id: i64, temp_path: &str) -> Result<bool, StorageError>;
    /// R9 Q8: how many local stores committed at or before
    /// `committed_before` still wait for their rename.
    async fn count_pending_renames(
        &self,
        committed_before: OffsetDateTime,
    ) -> Result<u64, StorageError>;
    /// B1: in-scope failed-unknown records initialised for a destination
    /// other than `scope.target_identity`, or for none: this target cannot
    /// settle them, so the settle reports them skipped (read-only). Lowest
    /// ids first, at most `limit`.
    async fn list_settle_skipped(
        &self,
        scope: &SettleScope<'_>,
        limit: u32,
    ) -> Result<Vec<SettleCandidate>, StorageError>;
    /// R7 L3 / R8 P4: every unsettled write (failed-unknown, or marked
    /// `stored_local` with no live lease at `now`), or those of
    /// `category_key`, lowest ids first (read-only).
    async fn list_failed_unknown(
        &self,
        category_key: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<Vec<FailedUnknownRecord>, StorageError>;
    /// Read a single unsettled write with the same eligibility and row
    /// version that the audit listing would report.
    async fn find_failed_unknown(
        &self,
        id: i64,
        now: OffsetDateTime,
    ) -> Result<Option<FailedUnknownRecord>, StorageError> {
        Ok(self
            .list_failed_unknown(None, now)
            .await?
            .into_iter()
            .find(|record| record.id == id))
    }
    /// R7 L3 / review #5 / R8: an operator confirmed an unsettled write's
    /// report at `confirmation.destination`. One transaction checks that no
    /// other record holds that destination (the authorisation's holder
    /// rule, PostgreSQL under the same destination lock; SQLite after the
    /// record UPDATE took the write lock), then does what
    /// [`Self::settle_found`] does, keeping `confirmation.note` as
    /// `last_error`.
    async fn confirm_settle_found(
        &self,
        confirmation: &SettleConfirmation<'_>,
    ) -> Result<ConfirmFoundOutcome, StorageError>;
    /// B1: the settle found unsettled write `id`'s report (a record of
    /// `category_key`). One transaction: `published_remote` with the
    /// receipt (`receipt` as in a stage advance), mark, path, candidates and
    /// lease cleared, and the snapshot's articles still `ready_for_publish`
    /// promoted (others are skipped). `false` = the record is no longer an
    /// unsettled write of that category; nothing written.
    async fn settle_found(
        &self,
        id: i64,
        category_key: &str,
        receipt: &PublishAdvanceExtras,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError>;
    /// R7 L3 / R8 D1: an operator ruled unsettled write `id`'s earlier write
    /// absent (only an operator does, R8 D1): `failed` (terminal for a
    /// `stored_local` record, R8 P4) with kind [`REMOTE_WRITE_ABSENT_KIND`],
    /// path, candidates and lease cleared, so its articles are selectable
    /// again. `category_key` = the record must be of this category (R8 P6).
    /// `false` = the record is no longer an unsettled write (of that
    /// category); nothing written.
    async fn settle_absent(
        &self,
        id: i64,
        category_key: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        self.confirm_settle_absent(&AbsentConfirmation {
            id,
            category_key,
            row_version: None,
            note: None,
            now,
        })
        .await
    }
    /// R9 Q1 / Q10: [`Self::settle_absent`] for an operator's confirmation:
    /// also guarded by the row version it was prepared against, and keeping
    /// its evidence as `last_error`, in the same statement.
    async fn confirm_settle_absent(
        &self,
        absent: &AbsentConfirmation<'_>,
    ) -> Result<bool, StorageError>;
    /// B1: a settle of unsettled write `id` that decided nothing:
    /// `updated_at` moves, so the next run tries the others first, and
    /// `next_attempt_at` becomes the later of its value and
    /// `retry_not_before` (S-b: the reset of a rate limit the lookup met;
    /// R8 P9: monotonic, `None` keeps a wait). `false` = the record is no
    /// longer an unsettled write.
    async fn touch_settle_attempt(
        &self,
        id: i64,
        now: OffsetDateTime,
        retry_not_before: Option<OffsetDateTime>,
    ) -> Result<bool, StorageError>;
    async fn reclaim_expired_leases(&self, now: OffsetDateTime) -> Result<u64, StorageError>;
    /// At most 100 older, idle pre-delivery snapshots. No article or item is deleted.
    async fn retire_stale_snapshots(
        &self,
        category: &str,
        timezone: &str,
        today: &str,
        cutoff: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Vec<i64>, StorageError>;
    /// W15 §4 sweep：阶段态（pending/snapshot_frozen/rendered/stored_local）+
    /// `stage_attempt_count >= max_attempts` + lease 空/过期 → `failed`。预算按
    /// 阶段计（ADR 0012）。保留既有 `last_error*`。返回转终态的行数。
    async fn terminalize_exhausted(
        &self,
        max_attempts: u32,
        now: OffsetDateTime,
    ) -> Result<u64, StorageError>;
    #[allow(clippy::too_many_arguments)]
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
    ) -> Result<TerminalAdvanceOutcome, StorageError>;
}

#[derive(Debug, Clone)]
pub struct PublishRecordRepo {
    pub(super) pool: StoragePool,
}

impl PublishRecordRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool: StoragePool::Sqlite(pool),
        }
    }

    /// W11-P3-C-4：PG 入口；旧 `new(SqlitePool)` thin wrapper 保留兼容。
    pub fn new_with_storage(pool: StoragePool) -> Self {
        Self { pool }
    }

    pub(super) fn storage_pool(&self) -> &StoragePool {
        &self.pool
    }
}
