// Defined before the repository modules so all three backfill operations
// expand the same UTC day predicate at compile time.
#[macro_use]
mod backfill_window;
pub mod ai_input;
pub mod article;
pub mod article_ai_result;
mod article_ai_result_impl;
mod article_ai_result_sql;
pub mod decision_result;
mod decision_result_impl;
mod decision_result_sql;
pub mod feed_entry;
mod feed_entry_impl;
mod feed_entry_insert;
mod feed_entry_sql;
pub mod feed_source;
mod feed_source_impl;
mod feed_source_sql;
pub mod legacy_ai;
// The same source-time projection drives publication selection and recovery.
macro_rules! publish_entries {
    (sqlite) => {
        include_str!("publish_entries.sqlite.sql")
    };
    (pg) => {
        "WITH publish_entries AS (SELECT id, source_id, summary_raw, published_at, \
         COALESCE(published_at, discovered_at) AS source_time FROM feed_entries) "
    };
}
mod publish_artifact;
pub mod publish_item;
mod publish_local_install;
pub mod publish_record;
mod publish_record_impl;
mod publish_record_sql;
pub mod raw_artifact;
pub mod reindex_job;
mod reindex_job_impl;
mod reindex_job_impl_pg;
mod reindex_job_impl_sqlite;
mod reindex_job_sql;
pub mod replay;
pub mod rule_version;
pub mod run_event;
pub mod screening;

/// SQLite window bound for TEXT `created_at` columns: UTC truncated to whole
/// seconds as `YYYY-MM-DD HH:MM:SS`, the `CURRENT_TIMESTAMP` layout. The
/// backfill window also normalizes numeric offsets in the stored value.
/// SQLite's `datetime()` is avoided: 3.46 rounds `23:59:59.999999` into the
/// next day.
pub(crate) fn sqlite_utc_seconds(value: time::OffsetDateTime) -> String {
    sqlite_seconds_with_separator(value, ' ')
}

fn sqlite_seconds_with_separator(value: time::OffsetDateTime, separator: char) -> String {
    let value = value.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}{separator}{:02}:{:02}:{:02}",
        value.year(),
        u8::from(value.month()),
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    )
}

// Source keys carry their original 0–9 fractional digits. For an inclusive
// upper endpoint, every spelling of its instant sorts <= the nine-digit key.
// For the lower endpoint, every spelling sorts >= the shortest equivalent.
fn sqlite_publish_until(at: time::OffsetDateTime) -> String {
    format!(
        "{}.{:09}",
        sqlite_seconds_with_separator(at, 'T'),
        at.nanosecond()
    )
}

fn sqlite_publish_since(at: time::OffsetDateTime) -> String {
    let mut bound = sqlite_publish_until(at);
    bound.truncate(bound.trim_end_matches('0').trim_end_matches('.').len());
    bound
}

pub use article::EntryPersistOutcome;
/// A deadline as stored (lease expiry, raw-response TTL): UTC, rounded up
/// to a whole millisecond. With [`sqlite_instant_cutoff`] rounding the
/// compared `now` down, SQLite's `julianday()` (millisecond precision)
/// compares deadlines exactly and never treats one as passed early; UTC keeps
/// the text parseable by SQLite date functions. Same rule as `feed_entries`
/// (`feed_entry_impl::stored_deadline`, plan/02 §5.3).
pub(crate) fn sqlite_stored_deadline(at: time::OffsetDateTime) -> time::OffsetDateTime {
    let at = at.to_offset(time::UtcOffset::UTC);
    match at.nanosecond() % 1_000_000 {
        0 => at,
        sub_ms => at + time::Duration::nanoseconds(i64::from(1_000_000 - sub_ms)),
    }
}

/// The `now` SQLite deadline predicates compare against: UTC, rounded down
/// to a whole millisecond, matching the precision of stored deadlines.
pub fn sqlite_instant_cutoff(now: time::OffsetDateTime) -> time::OffsetDateTime {
    let now = now.to_offset(time::UtcOffset::UTC);
    now - time::Duration::nanoseconds(i64::from(now.nanosecond() % 1_000_000))
}

/// SQLite bounds of a C9 window (R2-S1/S2): `julianday()` resolves source
/// times to the *nearest* millisecond, so both bounds are rounded **inward**
/// — the start up, the end down (UTC). Membership is exact at millisecond
/// granularity; a sub-millisecond source time within 0.5 ms of a bound can
/// still be classified by its rounded value (e.g. `.0006` vs a `.0008` start).
pub(crate) fn sqlite_window_bounds(
    window: FreshWindow,
) -> (time::OffsetDateTime, time::OffsetDateTime) {
    (
        sqlite_stored_deadline(window.since),
        sqlite_instant_cutoff(window.until),
    )
}

pub use article::{
    ArticleAiTaskCandidate, ArticleContentHash, ArticleInsertOutcome, ArticleRepo,
    ArticleRepository, BackfillArticleCandidate, ContentHashReindexCandidate, NewArticle,
    UpdateContentHashOutcome,
};
pub use article_ai_result::FreshWindow;
pub use article_ai_result::{
    AiCompleteArticleAdvance, AiSuccessOutcome, ArticleAiResultRepo, ArticleAiResultRepository,
    ClaimedAiResult, InsertPendingOutcome, NewAiResult, ReleaseSuccessOutcome,
    RepairPublishSkippedOutcome, RepairPublishSkippedRequest, ShareMark, ShareSide, ShareStage,
};
pub use decision_result::{
    ClaimedDecision, DecisionArticle, DecisionAttemptRecord, DecisionExecution, DecisionFailure,
    DecisionFailureMode, DecisionIdentity, DecisionRawRecord, DecisionResultRepo,
    DecisionResultRepository, DecisionResultState, DecisionSuccess, GeneratedPage,
};
pub use feed_entry::{
    ClaimedFeedEntry, FeedEntry, FeedEntryInsertOutcome, FeedEntryRepo, FeedEntryRepository,
    FeedEntryWriter, LinkHashReindexCandidate, NewFeedEntry, RecentFeedEntry,
    RecentFeedEntryFilter, RecentFeedEntryRepository, ResetFailedFilter, ResetFailedOutcome,
    UpdateLinkHashOutcome,
};
pub use feed_source::{FeedEndpoint, FeedRepresentation};
pub use feed_source::{
    FeedSourceRepo, FeedSourceRepository, LeaseGuardedWriteOutcome, RecentFeedSourceHealth,
    RecentFeedSourceHealthRepository,
};
pub use publish_artifact::{NewRenderArtifact, StoredRenderArtifact, StoredRenderArtifactMetadata};
pub use publish_item::{
    FreezeSnapshotItem, FreezeSnapshotOutcome, FreezeSnapshotStatus, PublishCandidateRow,
    PublishItemRepo, PublishItemRepository, SnapshotOwnershipConflict,
};
pub use publish_local_install::{LocalInstallDecision, LocalInstallGuard};
pub use publish_record::{
    AbsentConfirmation, AuthorizeOutcome, ClaimedPublishRecord, ConfirmFoundOutcome,
    FailedUnknownRecord, LocalPathHolder, LocalStoreCommit, LocalStoreOutcome,
    MAX_RECORDS_PER_WRITE_CHECK, MAX_UNVERIFIED_CANDIDATES, NewPublishRecord, PENDING_WRITE_NOTE,
    PendingRename, PublishAdvanceExtras, PublishRecord, PublishRecordRepo, PublishRecordRepository,
    PublishState, PublishTimestampField, REMOTE_WRITE_ABSENT_KIND, RecordedPendingRename,
    SettleCandidate, SettleConfirmation, SettleScope, TerminalAdvanceOutcome,
    TerminalAdvanceStatus, UNVERIFIED_WRITE_MARK_KIND, UnverifiedWriteUpdate, WriteAuthorization,
    is_git_blob_id,
};
pub use raw_artifact::{NewRawArtifact, RawArtifactRepo, RawArtifactRepository};
pub use reindex_job::{
    ClaimedReindexJob, FinishReindexTxOutcome, ReindexBatchCheckpoint, ReindexJob, ReindexJobRepo,
    ReindexJobRepository, ResumeReindexOutcome, StartReindexTxOutcome,
};
pub use replay::{
    HtmlReplaySource, ReplayArticleDigest, ReplayProjectionRepo, ReplayProjectionRepository,
};
pub use rule_version::{ConfigRotation, RuleVersion, RuleVersionRepo, RuleVersionRepository};
pub use run_event::{NewRunEvent, RunEventRepo, RunEventRepository};
