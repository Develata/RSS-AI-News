use rss_ai_news_config::ConfigError;
use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_runtime::RuntimeError;
use rss_ai_news_storage::StorageError;
use thiserror::Error;

use crate::exit_code::ExitCode;

#[derive(Debug, Error)]
pub enum CliError {
    /// 给领域命令补充稳定 command identity，同时保留底层错误分类与退出码。
    #[error("{source}")]
    CommandContext {
        command: &'static str,
        #[source]
        source: Box<CliError>,
    },
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("{0}")]
    Runtime(#[from] RuntimeError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Storage(#[from] StorageError),
    #[error("--dry-run is not supported by {command}, which writes")]
    DryRunUnsupported { command: &'static str },
    /// cli-semantics §4.8 line 290 + §6（参数错误 → exit 2）。`--abort
    /// <job_id>` 需要可解析的整数；非法输入归为 UserError。
    #[error("reindex --abort expects a positive integer job id, got: {raw}")]
    ReindexAbortInvalidJobId { raw: String },
    /// cli-semantics §4.8 line 312：`migrate run` 与 `running` reindex_job
    /// 互斥——规则升级走 reindex、schema 升级走 migrate，二者职责边界明确。
    /// migrate run 启动时若存在 `pending`/`running` 状态的 reindex_jobs 则
    /// 拒绝执行：`reindex --abort <id>`，或先把 job 跑完。有待应用迁移时本二进制
    /// 续跑不了这些 job（`reindex --target` 同样受 DR-S3 的门控），只能在停写者之前
    /// 用旧版二进制跑完。
    /// 归为 RuntimeError → exit 1（操作前提不满足，非参数错）。
    #[error(
        "migrate run blocked: {count} reindex job(s) still active — \
         abort them with `reindex --abort <id>`, or finish them first \
         (while migrations are pending, only the previous binary can); ids: {job_ids:?}"
    )]
    MigrateBlockedByRunningReindex { job_ids: Vec<i64>, count: usize },
    #[error(
        "migration 0014 blocked: {count} unfinished AI task(s) lack proven inputs. Stop writers, back up and review the entire queue before `migrate run --accept-legacy-holds COUNT`. See docs/operations/troubleshooting.md#ai_input_blocked"
    )]
    LegacyReviewRequired { count: i64 },
    #[error("migrate retire-legacy requires -C CATEGORY and --confirm")]
    LegacyConfirmationRequired,
    #[error(
        "no matching held legacy task. Check category, task id, prompt version, lease and input evidence. No task was changed"
    )]
    LegacyRetirementRefused,
    /// DR-S3：写命令打开库时有待应用迁移，但存在 `pending`/`running` 的
    /// reindex_jobs。与显式 `migrate run` 同一互斥：schema 不动，命令不执行。
    /// 这些 job 在新二进制上也续跑不了（`reindex --target` 走同一道门），
    /// 只能用本二进制 abort，或在停写者之前用旧版二进制跑完。
    /// 归为 RuntimeError → exit 1。
    #[error(
        "{pending_count} pending migration(s) {pending:?} not applied: {count} reindex job(s) still active — \
         this binary cannot resume them while migrations are pending: abort them with \
         `reindex --abort <id>`, or finish them with the previous binary, then run `migrate run`; ids: {job_ids:?}",
        pending_count = pending.len(),
        count = job_ids.len()
    )]
    PendingMigrationsBlockedByRunningReindex {
        pending: Vec<i64>,
        job_ids: Vec<i64>,
    },
    /// codex P4 评审 MEDIUM-2 修复：`migrate check` 检测到代码内嵌 migration
    /// 与数据库 `_sqlx_migrations` 表存在 drift（有未应用的版本号）。归为
    /// RuntimeError → exit 1（操作前提不满足，CI / 部署脚本据此触发 migrate run）。
    #[error(
        "migrate check: {count} pending migration version(s) — run `migrate run` to apply; \
         pending: {pending:?}, applied: {applied_count}",
        count = pending.len()
    )]
    MigrateCheckPending {
        pending: Vec<i64>,
        applied_count: usize,
    },
    /// DR-S1：没有待应用版本，但数据库迁移历史与代码内嵌不完全一致（checksum 不同、
    /// 有代码不认识的额外版本、或有未成功的行）。写命令打开库时 sqlx 会拒绝这种库，
    /// 所以 check 不能报 0。归为 RuntimeError → exit 1。
    #[error(
        "migrate check: migration history drift: {detail} — the database does not match this build's migrations"
    )]
    MigrateCheckDrift { detail: String },
    #[error("recent-entries requires --category")]
    RecentEntriesCategoryRequired,
    #[error(
        "recent-entries blocked by {count} pending migration version(s) — run `migrate run` first; pending: {pending:?}",
        count = pending.len()
    )]
    RecentEntriesMigrationPending { pending: Vec<i64> },
    #[error(
        "recent-entries migration state drift: {detail} — inspect the database and run `migrate run` explicitly"
    )]
    RecentEntriesMigrationDrift { detail: String },
    /// cli-semantics §4.8 line 287: `--target` 在非 `--abort` 模式下必填。
    /// clap 通过 `required_unless_present` 保证；这是兜底，正常分支不会触发。
    #[error("reindex requires --target unless --abort is given")]
    ReindexTargetRequired,
    #[error(
        "reindex --abort cannot be combined with --dry-run; remove --abort and specify --target to preview a reindex"
    )]
    ReindexAbortDryRun,
    #[error(
        "reindex upgrades global rules and cannot be restricted by --category; remove --category"
    )]
    ReindexCategoryFilterUnsupported,
    /// DR-R8-2: a `backfill` flag given with the target it does not apply
    /// to (`--repair-publish-skipped` is `--target ai` only,
    /// `--include-legacy-discovered` `--target extract` only). Refused before
    /// the configuration is loaded or the database opened, so a mistyped
    /// command neither runs a different operation nor migrates the database.
    #[error(
        "backfill {flag} only applies to --target {applies_to} (got --target {target}); nothing was run"
    )]
    BackfillFlagRequiresTarget {
        flag: &'static str,
        applies_to: &'static str,
        target: &'static str,
    },
    #[error("replay artifact not found: {kind}/{key}")]
    ReplayArtifactNotFound { kind: String, key: String },
    #[error("publish record not found: {idempotency_key}")]
    PublishRecordNotFound { idempotency_key: String },
    #[error("publish record is in conflicting state: {state}")]
    PublishConflict { state: String },
    /// R11-5: `rebuild-report --output <path>` where the path exists and is
    /// not a regular file; nothing was written, the path was never opened.
    /// `flag` is the one the path came from (`--output`, or
    /// `--to-registered-path` since R21-2).
    #[error("rebuild-report {flag} {path}: a {kind}, not a regular file")]
    RebuildOutputNotARegularFile {
        flag: &'static str,
        path: String,
        kind: &'static str,
    },
    /// R21-1: `publish --from-record` with `--category` or `--date`, which
    /// the record supplies. Refused before the configuration is loaded.
    #[error(
        "publish --from-record takes the category and the date from the record; remove {flag}; nothing was run"
    )]
    PublishFromRecordConflict { flag: &'static str },
    #[error("publish --resume-record uses the original record and destination; remove {flag}")]
    PublishResumeConflict { flag: &'static str },
    /// R21-2: `rebuild-report --to-registered-path` for a record whose
    /// registered report path cannot be written; nothing was written.
    #[error(
        "rebuild-report --to-registered-path: {reason}; nothing was written (stop and hand off)"
    )]
    RebuildRegisteredPathUnusable { reason: String },
    /// R22 (X1): `database-identity` opened a database it cannot identify
    /// (an in-memory SQLite database, a main file that is not a regular one,
    /// an unexpected PostgreSQL value).
    #[error("database-identity: {reason}")]
    DatabaseIdentityRefused { reason: String },
}

impl CliError {
    pub fn error_kind(&self) -> &'static str {
        match self {
            Self::CommandContext { source, .. } => source.error_kind(),
            Self::Config(_) => "config",
            Self::Runtime(RuntimeError::PublishResumeRefused { .. }) => "publish_resume_refused",
            Self::Runtime(_) => "runtime",
            Self::Io(_) => "io",
            Self::Storage(_) => "storage",
            Self::DryRunUnsupported { .. } | Self::ReindexAbortDryRun => "dry_run_unsupported",
            Self::ReindexAbortInvalidJobId { .. } => "reindex_abort_invalid_job_id",
            Self::ReindexTargetRequired => "reindex_target_required",
            Self::ReindexCategoryFilterUnsupported => "reindex_category_filter_unsupported",
            Self::BackfillFlagRequiresTarget { .. } => "backfill_flag_requires_target",
            Self::MigrateBlockedByRunningReindex { .. } => "migrate_blocked_by_running_reindex",
            Self::LegacyReviewRequired { .. } => "legacy_review_required",
            Self::LegacyConfirmationRequired => "legacy_confirmation_required",
            Self::LegacyRetirementRefused => "legacy_retirement_refused",
            Self::PendingMigrationsBlockedByRunningReindex { .. } => {
                "pending_migrations_blocked_by_running_reindex"
            }
            Self::MigrateCheckPending { .. } => "migrate_check_pending",
            Self::MigrateCheckDrift { .. } => "migrate_check_drift",
            Self::RecentEntriesCategoryRequired => "recent_entries_category_required",
            Self::RecentEntriesMigrationPending { .. } => "recent_entries_migration_pending",
            Self::RecentEntriesMigrationDrift { .. } => "recent_entries_migration_drift",
            Self::ReplayArtifactNotFound { .. } => "replay_artifact_not_found",
            Self::PublishRecordNotFound { .. } => "publish_record_not_found",
            Self::PublishConflict { .. } => "publish_conflict",
            Self::RebuildOutputNotARegularFile { .. } => "rebuild_output_not_a_regular_file",
            Self::PublishFromRecordConflict { .. } => "publish_from_record_conflict",
            Self::PublishResumeConflict { .. } => "publish_resume_conflict",
            Self::RebuildRegisteredPathUnusable { .. } => "rebuild_registered_path_unusable",
            Self::DatabaseIdentityRefused { .. } => "database_identity_refused",
        }
    }

    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::CommandContext { source, .. } => source.exit_code(),
            Self::Config(_) => ExitCode::ConfigError,
            // §4.8 line 327: reindex 参数错误 → exit 2 (UserError)。
            // `ReindexTargetRequired` 与 `ReindexAbortInvalidJobId` 都是 clap
            // 没接住的输入校验失败，归类参数错误。
            Self::ReindexTargetRequired
            | Self::ReindexAbortDryRun
            | Self::ReindexCategoryFilterUnsupported
            | Self::BackfillFlagRequiresTarget { .. }
            | Self::LegacyConfirmationRequired
            | Self::ReindexAbortInvalidJobId { .. }
            | Self::RecentEntriesCategoryRequired
            | Self::PublishFromRecordConflict { .. }
            | Self::PublishResumeConflict { .. }
            | Self::DryRunUnsupported { .. } => ExitCode::UserError,
            Self::Runtime(_)
            | Self::Io(_)
            | Self::Storage(_)
            | Self::MigrateBlockedByRunningReindex { .. }
            | Self::LegacyReviewRequired { .. }
            | Self::LegacyRetirementRefused
            | Self::PendingMigrationsBlockedByRunningReindex { .. }
            | Self::MigrateCheckPending { .. }
            | Self::MigrateCheckDrift { .. }
            | Self::RecentEntriesMigrationPending { .. }
            | Self::RecentEntriesMigrationDrift { .. }
            | Self::ReplayArtifactNotFound { .. }
            | Self::PublishRecordNotFound { .. }
            | Self::PublishConflict { .. }
            | Self::RebuildOutputNotARegularFile { .. }
            | Self::RebuildRegisteredPathUnusable { .. }
            | Self::DatabaseIdentityRefused { .. } => ExitCode::RuntimeError,
        }
    }

    pub fn display_user(&self) -> String {
        use rss_ai_news_observability::redact::{redact_authorization_header, redact_url_userinfo};
        use std::borrow::Cow;

        let message = match self {
            Self::CommandContext { source, .. } => source.display_user(),
            Self::Config(error) => error.to_string(),
            Self::Runtime(error) => error.display_user(),
            Self::Io(error) => format!("I/O error: {error}"),
            Self::Storage(error) => error.display_user(),
            Self::DryRunUnsupported { command } => format!(
                "--dry-run is not supported by `{command}` (it writes; only `reindex` and read-only commands accept it), so nothing was run"
            ),
            Self::ReindexAbortInvalidJobId { raw } => {
                format!("reindex --abort expects a positive integer job id, got: {raw}")
            }
            Self::ReindexTargetRequired => {
                "reindex requires --target unless --abort is given".to_string()
            }
            Self::ReindexCategoryFilterUnsupported
            | Self::ReindexAbortDryRun
            | Self::BackfillFlagRequiresTarget { .. } => self.to_string(),
            Self::MigrateBlockedByRunningReindex { .. }
            | Self::LegacyReviewRequired { .. }
            | Self::LegacyConfirmationRequired
            | Self::LegacyRetirementRefused => self.to_string(),
            Self::MigrateCheckPending {
                pending,
                applied_count,
            } => format!(
                "migrate check: {} pending migration version(s) — run `migrate run` to apply; \
                 pending: {pending:?}, applied: {applied_count}",
                pending.len()
            ),
            Self::MigrateCheckDrift { .. }
            | Self::PendingMigrationsBlockedByRunningReindex { .. } => self.to_string(),
            Self::RecentEntriesCategoryRequired => "recent-entries requires --category".to_string(),
            Self::RecentEntriesMigrationPending { pending } => format!(
                "recent-entries blocked by {} pending migration version(s) — \
                 run `migrate run` first; pending: {pending:?}",
                pending.len()
            ),
            Self::RecentEntriesMigrationDrift { detail } => format!(
                "recent-entries migration state drift: {detail} — \
                 inspect the database and run `migrate run` explicitly"
            ),
            Self::ReplayArtifactNotFound { kind, key } => {
                format!("replay artifact not found: {kind}/{key}")
            }
            Self::PublishRecordNotFound { idempotency_key } => {
                format!("publish record not found: {idempotency_key}")
            }
            Self::PublishConflict { state } => {
                format!("publish record is in conflicting state: {state}")
            }
            Self::RebuildOutputNotARegularFile { flag, path, kind } => format!(
                "rebuild-report {flag} {path}: it is a {kind}, not a regular file; nothing was \
                 written and it was not opened (inspect it; replace or remove it only deliberately, \
                 then run again)"
            ),
            Self::PublishFromRecordConflict { .. }
            | Self::PublishResumeConflict { .. }
            | Self::RebuildRegisteredPathUnusable { .. }
            | Self::DatabaseIdentityRefused { .. } => self.to_string(),
        };
        let header_safe = redact_authorization_header(&message);
        match redact_url_userinfo(&header_safe) {
            Cow::Owned(redacted) => redacted,
            Cow::Borrowed(_) => match header_safe {
                Cow::Owned(redacted) => redacted,
                Cow::Borrowed(_) => message,
            },
        }
    }

    pub fn command_name(&self) -> &str {
        match self {
            Self::CommandContext { command, .. } => command,
            Self::DryRunUnsupported { command } => command,
            Self::ReindexAbortInvalidJobId { .. }
            | Self::ReindexAbortDryRun
            | Self::ReindexTargetRequired
            | Self::ReindexCategoryFilterUnsupported => "reindex",
            Self::BackfillFlagRequiresTarget { .. } => "backfill",
            Self::MigrateBlockedByRunningReindex { .. }
            | Self::LegacyReviewRequired { .. }
            | Self::LegacyConfirmationRequired
            | Self::LegacyRetirementRefused
            | Self::MigrateCheckPending { .. }
            | Self::MigrateCheckDrift { .. } => "migrate",
            Self::RecentEntriesCategoryRequired
            | Self::RecentEntriesMigrationPending { .. }
            | Self::RecentEntriesMigrationDrift { .. } => "recent-entries",
            Self::ReplayArtifactNotFound { .. } => "replay",
            Self::PublishRecordNotFound { .. }
            | Self::PublishConflict { .. }
            | Self::PublishFromRecordConflict { .. }
            | Self::PublishResumeConflict { .. } => "publish",
            Self::RebuildRegisteredPathUnusable { .. } => "rebuild-report",
            Self::DatabaseIdentityRefused { .. } => "database-identity",
            _ => "unknown",
        }
    }

    pub fn in_command(self, command: &'static str) -> Self {
        match self {
            context @ Self::CommandContext { .. } => context,
            source => Self::CommandContext {
                command,
                source: Box::new(source),
            },
        }
    }
}

impl From<rss_ai_news_feed::FeedError> for CliError {
    fn from(value: rss_ai_news_feed::FeedError) -> Self {
        Self::Runtime(RuntimeError::Feed(value))
    }
}

impl From<rss_ai_news_extractor::ExtractorError> for CliError {
    fn from(value: rss_ai_news_extractor::ExtractorError) -> Self {
        Self::Runtime(RuntimeError::Extractor(value))
    }
}

impl From<rss_ai_news_ai::AiError> for CliError {
    fn from(value: rss_ai_news_ai::AiError) -> Self {
        Self::Runtime(RuntimeError::Ai(value))
    }
}

impl From<rss_ai_news_publish::PublishError> for CliError {
    fn from(value: rss_ai_news_publish::PublishError) -> Self {
        Self::Runtime(RuntimeError::Publish(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_errors_redact_embedded_credentials() {
        let error = CliError::Runtime(RuntimeError::Config("upstream https://private-user:private-pass@example.test/api?key=private-query Authorization: Bearer private-bearer".into()));
        let message = error.display_user();
        for secret in [
            "private-user",
            "private-pass",
            "private-query",
            "private-bearer",
        ] {
            assert!(!message.contains(secret));
        }
    }
}
