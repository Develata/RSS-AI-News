//! Persistence layer: SQLite-first with PostgreSQL as replacement target.
//!
//! Owns migrations, repository traits and SQLite adapters.

pub mod error;
pub mod identity;
pub mod lease;
pub mod migrate;
pub mod pool;
pub mod repo;

pub use error::{StorageError, classify_db_error};
pub use identity::{OpenedDatabase, POSTGRES_IDENTITY_SQL, opened_database};
pub use lease::{ClaimRequest, ReleaseFailureOutcome, build_owner_id, lease_expires_at};
pub use migrate::{
    MigrationHistory, applied_migration_versions, embedded_migration_versions,
    ensure_migration_state_exact, migration_history, pending_migration_versions, run_migrations,
    table_exists,
};
pub use pool::{
    PG_HOSTADDR_UNSUPPORTED, StoragePool, build_pg_pool, build_sqlite_pool,
    build_sqlite_read_only_pool, pg_hostaddr_in_use, pghostaddr_set,
};
pub use repo::EntryPersistOutcome;
pub use repo::SnapshotOwnershipConflict;
pub use repo::{
    AbsentConfirmation, AuthorizeOutcome, ConfirmFoundOutcome, FailedUnknownRecord,
    LocalPathHolder, LocalStoreCommit, LocalStoreOutcome, MAX_RECORDS_PER_WRITE_CHECK,
    MAX_UNVERIFIED_CANDIDATES, PENDING_WRITE_NOTE, PendingRename, REMOTE_WRITE_ABSENT_KIND,
    RecordedPendingRename, SettleCandidate, SettleConfirmation, SettleScope,
    UNVERIFIED_WRITE_MARK_KIND, WriteAuthorization, is_git_blob_id,
};
pub use repo::{
    AiCompleteArticleAdvance, AiSuccessOutcome, ArticleAiResultRepo, ArticleAiResultRepository,
    ArticleAiTaskCandidate, ArticleContentHash, ArticleInsertOutcome, ArticleRepo,
    ArticleRepository, BackfillArticleCandidate, ClaimedAiResult, ClaimedDecision,
    ClaimedFeedEntry, ClaimedPublishRecord, ClaimedReindexJob, ConfigRotation,
    ContentHashReindexCandidate, DecisionArticle, DecisionAttemptRecord, DecisionExecution,
    DecisionFailure, DecisionFailureMode, DecisionIdentity, DecisionRawRecord, DecisionResultRepo,
    DecisionResultRepository, DecisionResultState, DecisionSuccess, FeedEntry,
    FeedEntryInsertOutcome, FeedEntryRepo, FeedEntryRepository, FeedEntryWriter, FeedSourceRepo,
    FeedSourceRepository, FinishReindexTxOutcome, FreezeSnapshotItem, FreezeSnapshotOutcome,
    FreezeSnapshotStatus, GeneratedPage, InsertPendingOutcome, LeaseGuardedWriteOutcome,
    LinkHashReindexCandidate, NewAiResult, NewArticle, NewFeedEntry, NewPublishRecord,
    NewRawArtifact, NewRunEvent, PublishAdvanceExtras, PublishCandidateRow, PublishItemRepo,
    PublishItemRepository, PublishRecord, PublishRecordRepo, PublishRecordRepository, PublishState,
    PublishTimestampField, RawArtifactRepo, RawArtifactRepository, RecentFeedEntry,
    RecentFeedEntryFilter, RecentFeedEntryRepository, RecentFeedSourceHealth,
    RecentFeedSourceHealthRepository, ReindexBatchCheckpoint, ReindexJob, ReindexJobRepo,
    ReindexJobRepository, ReleaseSuccessOutcome, RepairPublishSkippedOutcome,
    RepairPublishSkippedRequest, ResetFailedFilter, ResetFailedOutcome, ResumeReindexOutcome,
    RuleVersion, RuleVersionRepo, RuleVersionRepository, RunEventRepo, RunEventRepository,
    StartReindexTxOutcome, TerminalAdvanceOutcome, TerminalAdvanceStatus, UnverifiedWriteUpdate,
    UpdateContentHashOutcome, UpdateLinkHashOutcome,
};
pub use repo::{FeedEndpoint, FeedRepresentation, FreshWindow, ShareMark, ShareSide, ShareStage};
pub use repo::{
    HtmlReplaySource, ReplayArticleDigest, ReplayProjectionRepo, ReplayProjectionRepository,
};
pub use repo::{LocalInstallDecision, LocalInstallGuard};
pub use repo::{NewRenderArtifact, StoredRenderArtifact, StoredRenderArtifactMetadata};
