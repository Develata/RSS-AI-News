//! [`PublishFlow`] 的 store_local 阶段：claim → 渲染 → 落本地 → 推进/终态。

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{PublishError, StagedRename};
use rss_ai_news_report::RenderConfig;
use rss_ai_news_storage::{
    ClaimRequest, LocalPathHolder, LocalStoreCommit, LocalStoreOutcome, PublishAdvanceExtras,
    PublishState, PublishTimestampField, TerminalAdvanceOutcome, TerminalAdvanceStatus,
    build_owner_id, lease_expires_at,
};
use serde_json::json;
use time::{Duration, OffsetDateTime};

use super::dto::{PublishStoreLocalOptions, PublishStoreLocalOutcome, PublishStoreLocalStatus};
use super::{OwnershipGuard, PublishFlow, render_templates_from_ctx, rendered_timestamp};
use crate::RuntimeError;
use crate::events::RunEventEmitter;

const PHASE: &str = "store_local";
/// B2: the record's report would overwrite another category's local file.
const LOCAL_PATH_CONFLICT: &str = "local_path_conflict";
/// R8 D2 / R9 Q8: most pending renames one maintenance pass takes; a
/// failing one never stops the pass, and the rest are counted in an event.
const PENDING_RENAME_LIMIT: u32 = 500;

/// R10-3: why a pending local rename is still there after a maintenance
/// pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameLeftReason {
    /// Committed less than one publish lease ago: its own run may still
    /// rename it; the pass does not touch it.
    WithinLease { lease_seconds: u64 },
    /// Due, but not taken by this pass (at most 500 per pass).
    NotTaken,
    /// The temp file is gone and the path does not hold the committed report
    /// (or is not a regular file).
    ReportMissing,
    /// The rename, its check, or clearing the mark failed (or the pass could
    /// not list the pending renames).
    Failed(String),
}

/// R10-3: one pending local rename left after
/// [`PublishFlow::publish_maintenance`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRenameLeft {
    pub publish_record_id: i64,
    /// `None` = the record holds no `local_path` (R11-4).
    pub local_path: Option<String>,
    pub temp_path: String,
    pub reason: RenameLeftReason,
}

impl PendingRenameLeft {
    /// `within_lease`, `not_taken`, `report_missing` or `failed`.
    pub fn kind(&self) -> &'static str {
        match self.reason {
            RenameLeftReason::WithinLease { .. } => "within_lease",
            RenameLeftReason::NotTaken => "not_taken",
            RenameLeftReason::ReportMissing => "report_missing",
            RenameLeftReason::Failed(_) => "failed",
        }
    }

    pub fn describe(&self) -> String {
        match &self.reason {
            RenameLeftReason::WithinLease { lease_seconds } => format!(
                "committed less than one publish lease ({lease_seconds} s) ago; its own run may \
                 still rename it: stop the writers, wait one lease and run again"
            ),
            RenameLeftReason::NotTaken => format!(
                "not taken by this pass (at most {PENDING_RENAME_LIMIT} per pass): run again"
            ),
            RenameLeftReason::ReportMissing => format!(
                "the temp file {} is gone and the path does not hold the committed report",
                self.temp_path
            ),
            RenameLeftReason::Failed(error) => format!("not completed: {error}"),
        }
    }

    /// The command that regenerates the report, where that is the remedy
    /// (`rebuild_command`: the path as one shell word, R20-3).
    pub fn rebuild_hint(&self) -> Option<String> {
        let local_path = self.local_path.as_deref()?;
        matches!(self.reason, RenameLeftReason::ReportMissing)
            .then(|| rebuild_command(self.publish_record_id, local_path))
    }
}

/// R20-3: `value` as one POSIX shell word, for a command an operator copies:
/// single-quoted, each `'` written `'\''`, so a space, `$`, a backquote, `\`
/// or `'` stays itself. `None` when it holds a control character (a path
/// registered before T2): such a value is never printed raw in a command.
pub(super) fn shell_word(value: &str) -> Option<String> {
    (!value.chars().any(char::is_control)).then(|| format!("'{}'", value.replace('\'', "'\\''")))
}

/// R20-3: the command that regenerates publish record `id`'s report at
/// `local_path`, or, for a path with a control character (registered before
/// T2), the instruction to stop and hand off instead of a command.
fn rebuild_command(id: i64, local_path: &str) -> String {
    match shell_word(local_path) {
        Some(path) => format!("rss-ai-news rebuild-report --publish-id {id} --output {path}"),
        None => format!(
            "no command: the report path of publish record {id} contains a control character \
             (registered before such paths were rejected); stop and hand off"
        ),
    }
}

/// R10-3: what one maintenance pass did with the pending local renames.
pub(super) struct RenamePass {
    /// Stores committed at or before it were due.
    cutoff: OffsetDateTime,
    /// The due records the pass left, and why.
    left: std::collections::HashMap<i64, RenameLeftReason>,
    /// The pass could not list the due records.
    listing_error: Option<String>,
}

impl PublishFlow {
    pub async fn store_local(&self, opts: PublishStoreLocalOptions) -> PublishStoreLocalOutcome {
        self.store_local_record_inner(None, opts).await
    }

    pub async fn store_local_record(
        &self,
        publish_record_id: i64,
        opts: PublishStoreLocalOptions,
    ) -> PublishStoreLocalOutcome {
        self.store_local_record_inner(Some(publish_record_id), opts)
            .await
    }

    async fn store_local_record_inner(
        &self,
        publish_record_id: Option<i64>,
        opts: PublishStoreLocalOptions,
    ) -> PublishStoreLocalOutcome {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };

        // W15 §5：publish CLI 断点续跑时 store_local 可能是本次 run 的首次
        // claim（record 停在 rendered），同样接 ① + ②（codex W15-P4 复审）。
        self.run_publish_maintenance(&emitter).await;

        let now = OffsetDateTime::now_utc();
        let owner = build_owner_id();
        let claim = ClaimRequest {
            owner: owner.clone(),
            now,
            lease_expires_at: lease_expires_at(
                now,
                Duration::seconds(self.ctx.lease.publish_duration_seconds as i64),
            ),
            batch_size: 1,
            max_attempts: self.ctx.retry.publish_max_attempts,
        };
        let claimed_result = if let Some(publish_record_id) = publish_record_id {
            self.ctx
                .publish_record_repo
                .claim_publish_by_ids(&claim, PublishState::Rendered, &[publish_record_id])
                .await
        } else {
            self.ctx
                .publish_record_repo
                .claim_rendered_for_local_store(&claim)
                .await
        };
        let claimed = match claimed_result {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!("claim rendered for local store failed: {error}");
                return PublishStoreLocalOutcome {
                    publish_record_id: 0,
                    status: PublishStoreLocalStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    local_path: None,
                    item_count: 0,
                };
            }
        };
        let claimed = match claimed.into_iter().next() {
            Some(claimed) => claimed,
            None => {
                return PublishStoreLocalOutcome {
                    publish_record_id: 0,
                    status: PublishStoreLocalStatus::NothingToClaim,
                    local_path: None,
                    item_count: 0,
                };
            }
        };

        match self
            .guard_snapshot_ownership(
                claimed.id,
                &owner,
                PublishState::Rendered,
                false,
                PHASE,
                &emitter,
            )
            .await
        {
            OwnershipGuard::Clear => {}
            OwnershipGuard::Conflict { article_id } => {
                return PublishStoreLocalOutcome {
                    publish_record_id: claimed.id,
                    status: PublishStoreLocalStatus::ArticleConflict { article_id },
                    local_path: None,
                    item_count: 0,
                };
            }
            OwnershipGuard::Failed { error_kind } => {
                return PublishStoreLocalOutcome {
                    publish_record_id: claimed.id,
                    status: PublishStoreLocalStatus::Failed { error_kind },
                    local_path: None,
                    item_count: 0,
                };
            }
        }

        let render_config = RenderConfig {
            category_display_name: opts.category_display_name,
            report_title: opts.report_title,
            generated_at: rendered_timestamp(claimed.rendered_at, opts.generated_at),
            templates: render_templates_from_ctx(&self.ctx, opts.path_template.as_deref()),
        };
        let report = match rss_ai_news_report::rebuild_markdown(
            self.ctx.publish_record_repo.as_ref(),
            self.ctx.publish_item_repo.as_ref(),
            claimed.id,
            &render_config,
        )
        .await
        {
            Ok(report) => report,
            Err(error) => {
                self.fail_claimed(claimed.id, &owner, &error, PHASE, now, &emitter)
                    .await;
                return PublishStoreLocalOutcome {
                    publish_record_id: claimed.id,
                    status: PublishStoreLocalStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    local_path: None,
                    item_count: 0,
                };
            }
        };

        let items = match self
            .ctx
            .publish_item_repo
            .list_by_publish_record(claimed.id)
            .await
        {
            Ok(items) => items,
            Err(error) => {
                self.release_classified_failure(
                    claimed.id,
                    &owner,
                    &error,
                    "store_local.list_items",
                    now,
                    &emitter,
                )
                .await;
                return PublishStoreLocalOutcome {
                    publish_record_id: claimed.id,
                    status: PublishStoreLocalStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    local_path: None,
                    item_count: 0,
                };
            }
        };
        let item_count = items.len() as u32;

        // B2 / R8 D2: the report is written to a temp file next to its final
        // path; one transaction then checks that no record of another
        // category stored a report at that path (two categories whose
        // templates differ only in field order, `{month}/{day}` vs
        // `{day}/{month}`, map different dates to one file; the path is
        // compared as stored), records the path and the pending rename and,
        // local only, promotes the articles; only then is the temp file
        // renamed into place. A crash before the commit leaves no report at
        // the path and the articles unpublished; one after it leaves the
        // pending rename, which the next run's maintenance completes.
        let staged = match self.ctx.publish_target_local.stage_local(&report).await {
            Ok(staged) => staged,
            Err(error) => {
                return self
                    .release_local_write_failure(
                        claimed.id, &owner, &error, item_count, now, &emitter,
                    )
                    .await;
            }
        };
        let (local_path, pending_rename, extras) = match staged {
            Some(staged) => (
                Some(staged.local_path),
                Some(staged.temp_path),
                PublishAdvanceExtras::default(),
            ),
            None => {
                // A target that cannot stage writes in place first.
                match self.ctx.publish_target_local.publish(&report).await {
                    Ok(artifact) => (
                        artifact.local_path.clone(),
                        None,
                        PublishAdvanceExtras {
                            local_path: artifact.local_path,
                            remote_target: artifact.remote_target,
                            commit_sha: artifact.commit_sha,
                        },
                    ),
                    Err(error) => {
                        return self
                            .release_local_write_failure(
                                claimed.id, &owner, &error, item_count, now, &emitter,
                            )
                            .await;
                    }
                }
            }
        };
        let local_only = claimed.remote_target.is_none();
        let promote_article_ids: Vec<i64> = if local_only {
            items.into_iter().map(|item| item.article_id).collect()
        } else {
            Vec::new()
        };
        let Some(local_path) = local_path else {
            // No local file (a target that records none): nothing to hold.
            return self
                .advance_without_local_file(
                    claimed.id,
                    &owner,
                    local_only,
                    promote_article_ids,
                    extras,
                    item_count,
                    now,
                    &emitter,
                )
                .await;
        };
        let to = if local_only {
            PublishState::PublishedLocal
        } else {
            PublishState::StoredLocal
        };
        let committed = self
            .ctx
            .publish_record_repo
            .commit_local_store(&LocalStoreCommit {
                id: claimed.id,
                owner: &owner,
                category_key: &claimed.category_key,
                local_path: &local_path,
                pending_rename: pending_rename.as_deref(),
                to,
                promote_article_ids,
                extras,
                // R9 Q7: the commit's own time (the storage orders it after
                // the path's earlier stores), not the claim's.
                now: OffsetDateTime::now_utc(),
            })
            .await;
        let discard = || async {
            if let Some(temp) = &pending_rename {
                self.ctx
                    .publish_target_local
                    .discard_staged_local(temp)
                    .await;
            }
        };
        let outcome = |status| PublishStoreLocalOutcome {
            publish_record_id: claimed.id,
            status,
            local_path: Some(local_path.clone()),
            item_count,
        };
        match committed {
            Ok(LocalStoreOutcome::Committed) => {}
            Ok(LocalStoreOutcome::HeldBy(holder)) => {
                discard().await;
                return self
                    .refuse_local_path(
                        &claimed.category_key,
                        claimed.id,
                        &owner,
                        &local_path,
                        &holder,
                        item_count,
                        now,
                        &emitter,
                    )
                    .await;
            }
            Ok(LocalStoreOutcome::PublishRecordConflict) => {
                discard().await;
                return outcome(PublishStoreLocalStatus::Conflicted);
            }
            Ok(LocalStoreOutcome::ArticleStateConflict { article_id }) => {
                discard().await;
                return outcome(PublishStoreLocalStatus::ArticleConflict { article_id });
            }
            Err(error) => {
                // The commit may have landed (a lost acknowledgement): the
                // temp file is kept for its pending rename.
                return outcome(PublishStoreLocalStatus::Failed {
                    error_kind: error.error_kind().to_string(),
                });
            }
        }
        if let Some(temp) = &pending_rename {
            self.finish_pending_rename(claimed.id, temp, &local_path, &emitter)
                .await;
        }
        if local_only {
            emitter
                .emit(
                    "publish_succeeded",
                    "info",
                    Some("publish_record"),
                    Some(claimed.id),
                    "published locally",
                    Some(json!({
                        "phase": "store_local",
                        "mode": "local_only",
                        "item_count": item_count
                    })),
                )
                .await;
            outcome(PublishStoreLocalStatus::PublishedLocal)
        } else {
            outcome(PublishStoreLocalStatus::StoredLocal)
        }
    }

    /// R8 D2: renames the committed record's temp file into place and
    /// clears its pending rename; a failed rename (or directory sync) is
    /// reported and left to the next run's maintenance (the record is
    /// committed either way). R9 Q5: a temp file that is gone clears the
    /// pending rename only when the path holds the committed report;
    /// otherwise it is kept and the missing report reported.
    async fn finish_pending_rename(
        &self,
        publish_record_id: i64,
        temp: &str,
        local_path: &str,
        emitter: &RunEventEmitter<'_>,
    ) -> Option<RenameLeftReason> {
        match self
            .ctx
            .publish_target_local
            .commit_staged_local(temp, local_path)
            .await
        {
            Ok(StagedRename::Missing) => {
                emitter
                    .emit(
                        "publish_local_file_missing",
                        "warn",
                        Some("publish_record"),
                        Some(publish_record_id),
                        &match shell_word(local_path) {
                            Some(_) => format!(
                                "the report of publish record {publish_record_id} is not in place \
                                 at {local_path} and its temp file is gone; regenerate it with \
                                 `{}` (the pending rename is kept until the report is in place)",
                                rebuild_command(publish_record_id, local_path)
                            ),
                            None => format!(
                                "the report of publish record {publish_record_id} is not in place \
                                 at {local_path:?} and its temp file is gone; {} (the pending \
                                 rename is kept)",
                                rebuild_command(publish_record_id, local_path)
                            ),
                        },
                        Some(json!({
                            "phase": "store_local",
                            "local_path": local_path,
                            "temp_path": temp,
                        })),
                    )
                    .await;
                Some(RenameLeftReason::ReportMissing)
            }
            Ok(StagedRename::Renamed | StagedRename::AlreadyInPlace) => {
                match self
                    .ctx
                    .publish_record_repo
                    .clear_pending_rename(publish_record_id, temp)
                    .await
                {
                    Ok(_) => None,
                    Err(error) => {
                        tracing::warn!(
                            publish_record_id,
                            ?error,
                            "pending rename done but not cleared; the next run clears it"
                        );
                        Some(RenameLeftReason::Failed(format!(
                            "renamed, but the mark was not cleared: {}",
                            error.display_user()
                        )))
                    }
                }
            }
            Err(error) => {
                emitter
                    .emit(
                        "publish_local_rename_pending",
                        "warn",
                        Some("publish_record"),
                        Some(publish_record_id),
                        &format!(
                            "report recorded but not yet in place at {local_path}: {}; later \
                             maintenance runs retry it; while the cause of a refusal remains the \
                             mark stays, unless a newer commit of the same path supersedes it",
                            error.display_user()
                        ),
                        Some(json!({
                            "phase": "store_local",
                            "local_path": local_path,
                            "temp_path": temp,
                            "error_kind": error.error_kind(),
                        })),
                    )
                    .await;
                Some(RenameLeftReason::Failed(error.display_user()))
            }
        }
    }

    /// R8 D2 maintenance: completes the renames of local stores committed
    /// longer than a publish lease ago (their own run is over; the commit
    /// time is the store's `local_stored_at`, R9 Q7): the temp file is
    /// renamed into place, or discarded when a later store recorded the same
    /// path. A report that is not in place while its temp file is gone is
    /// reported (R9 Q5): `rebuild-report --publish-id <id>` regenerates it.
    /// R9 Q8: one failing rename never stops the pass; at most
    /// [`PENDING_RENAME_LIMIT`] are taken, the rest counted in an event.
    pub(super) async fn complete_pending_renames(
        &self,
        emitter: &RunEventEmitter<'_>,
    ) -> RenamePass {
        let cutoff = OffsetDateTime::now_utc()
            - Duration::seconds(
                i64::try_from(self.ctx.lease.publish_duration_seconds).unwrap_or(i64::MAX),
            );
        let mut pass = RenamePass {
            cutoff,
            left: std::collections::HashMap::new(),
            listing_error: None,
        };
        let pending = match self
            .ctx
            .publish_record_repo
            .list_pending_renames(cutoff, PENDING_RENAME_LIMIT)
            .await
        {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(?error, "listing pending local renames failed");
                pass.listing_error = Some(error.display_user());
                return pass;
            }
        };
        if pending.len() >= PENDING_RENAME_LIMIT as usize {
            self.report_unprocessed_renames(cutoff, pending.len(), emitter)
                .await;
        }
        for rename in pending {
            if rename.superseded {
                self.ctx
                    .publish_target_local
                    .discard_staged_local(&rename.temp_path)
                    .await;
                if let Err(error) = self
                    .ctx
                    .publish_record_repo
                    .clear_pending_rename(rename.id, &rename.temp_path)
                    .await
                {
                    tracing::warn!(
                        publish_record_id = rename.id,
                        ?error,
                        "pending rename not cleared"
                    );
                    pass.left.insert(
                        rename.id,
                        RenameLeftReason::Failed(format!(
                            "superseded, but the mark was not cleared: {}",
                            error.display_user()
                        )),
                    );
                }
                continue;
            }
            if let Some(reason) = self
                .finish_pending_rename(rename.id, &rename.temp_path, &rename.local_path, emitter)
                .await
            {
                pass.left.insert(rename.id, reason);
            }
        }
        pass
    }

    /// R10-3 (`rss-ai-news publish-maintenance`): the publish maintenance
    /// alone — lease reclaim, exhausted sweep, the pending local renames
    /// (the same rename, final mode, fsync and content check as every stage
    /// entry) — then every pending local rename still recorded, at any age,
    /// with the reason it is left. Empty = none left. R11-4: the inventory
    /// has no filter but the pending rename itself; a record without a
    /// `local_path`, or whose `local_stored_at` is missing or unreadable, is
    /// `failed` (the work pass could not take it).
    pub async fn publish_maintenance(&self) -> Result<Vec<PendingRenameLeft>, RuntimeError> {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };
        let pass = self.run_publish_maintenance(&emitter).await;
        let repo = &self.ctx.publish_record_repo;
        let due: std::collections::HashSet<i64> = repo
            .list_pending_renames(pass.cutoff, u32::MAX)
            .await?
            .into_iter()
            .map(|rename| rename.id)
            .collect();
        let left = repo
            .list_all_pending_renames()
            .await?
            .into_iter()
            .map(|rename| {
                let reason = match pass.left.get(&rename.id) {
                    _ if rename.local_path.is_none() => RenameLeftReason::Failed(
                        "no local_path is recorded: where its report goes is unknown".to_string(),
                    ),
                    _ if !rename.stored_at_valid => RenameLeftReason::Failed(
                        "local_stored_at is missing or unreadable: when it committed is unknown"
                            .to_string(),
                    ),
                    Some(reason) => reason.clone(),
                    None if !due.contains(&rename.id) => RenameLeftReason::WithinLease {
                        lease_seconds: self.ctx.lease.publish_duration_seconds,
                    },
                    None => match &pass.listing_error {
                        Some(error) => RenameLeftReason::Failed(format!(
                            "the pending renames could not be listed: {error}"
                        )),
                        None => RenameLeftReason::NotTaken,
                    },
                };
                PendingRenameLeft {
                    publish_record_id: rename.id,
                    local_path: rename.local_path,
                    temp_path: rename.temp_path,
                    reason,
                }
            })
            .collect();
        Ok(left)
    }

    /// R9 Q8: how many pending renames one pass did not take (counted, or
    /// not countable), in one event.
    async fn report_unprocessed_renames(
        &self,
        cutoff: OffsetDateTime,
        taken: usize,
        emitter: &RunEventEmitter<'_>,
    ) {
        let (not_processed, reason) = match self
            .ctx
            .publish_record_repo
            .count_pending_renames(cutoff)
            .await
        {
            Ok(total) => {
                let rest = total.saturating_sub(taken as u64);
                if rest == 0 {
                    return;
                }
                (
                    Some(rest),
                    format!("{rest} more pending local renames wait for a later run"),
                )
            }
            Err(error) => (
                None,
                format!(
                    "more pending local renames may wait for a later run (not counted: {})",
                    error.display_user()
                ),
            ),
        };
        emitter
            .emit(
                "publish_local_rename_pending",
                "warn",
                None,
                None,
                &reason,
                Some(json!({
                    "phase": "store_local",
                    "not_processed": not_processed,
                    "limit": PENDING_RENAME_LIMIT,
                })),
            )
            .await;
    }

    /// A failed local write (stage or in-place): released by
    /// classification, as before the commit nothing was recorded.
    async fn release_local_write_failure(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &PublishError,
        item_count: u32,
        now: OffsetDateTime,
        emitter: &RunEventEmitter<'_>,
    ) -> PublishStoreLocalOutcome {
        // W15 §3：retryable 路径在 release SQL 内按预算折叠（耗尽 → failed）。
        let mut budget_exhausted = false;
        let release_result = if error.is_retryable() {
            self.ctx
                .publish_record_repo
                .release_retryable_failure(
                    publish_record_id,
                    owner,
                    &error.display_user(),
                    error.error_kind(),
                    self.ctx.retry.publish_max_attempts,
                    now,
                )
                .await
                .map(|outcome| {
                    budget_exhausted = outcome.exhausted;
                    outcome.released
                })
        } else {
            self.ctx
                .publish_record_repo
                .release_permanent_failure(
                    publish_record_id,
                    owner,
                    &error.display_user(),
                    error.error_kind(),
                    // A `rendered` record holds no candidates (R6).
                    rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
                    now,
                )
                .await
        };
        if let Err(persist_err) = release_result {
            tracing::warn!(
                publish_record_id,
                phase = "store_local.target_publish",
                retryable = error.is_retryable(),
                ?persist_err,
                "release_*_failure 持久化失败；保留上游错误向上抛（F15-fix4）"
            );
        }
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &error.display_user(),
                Some(json!({
                    "phase": "store_local",
                    "error_kind": error.error_kind(),
                    "budget_exhausted": budget_exhausted
                })),
            )
            .await;
        PublishStoreLocalOutcome {
            publish_record_id,
            status: PublishStoreLocalStatus::Failed {
                error_kind: error.error_kind().to_string(),
            },
            local_path: None,
            item_count,
        }
    }

    /// B2: another category's record stored its report at `local_path`;
    /// nothing was written there, the record fails `local_path_conflict`.
    #[allow(clippy::too_many_arguments)]
    async fn refuse_local_path(
        &self,
        category_key: &str,
        publish_record_id: i64,
        owner: &str,
        local_path: &str,
        holder: &LocalPathHolder,
        item_count: u32,
        now: OffsetDateTime,
        emitter: &RunEventEmitter<'_>,
    ) -> PublishStoreLocalOutcome {
        let message = format!(
            "local path {local_path} already holds the report of category {} (publish record \
             {}); category {category_key} would overwrite it. Add {{category_key}} to the path \
             template so each category writes its own files",
            holder.category_key, holder.id
        );
        if let Err(persist_err) = self
            .ctx
            .publish_record_repo
            .release_permanent_failure(
                publish_record_id,
                owner,
                &message,
                LOCAL_PATH_CONFLICT,
                // A `rendered` record holds no candidates (R6).
                rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
                now,
            )
            .await
        {
            tracing::warn!(
                publish_record_id,
                phase = "store_local.local_path_check",
                ?persist_err,
                "release_permanent_failure 持久化失败；lease 回收仍可兜底"
            );
        }
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": "store_local",
                    "error_kind": LOCAL_PATH_CONFLICT,
                    "local_path": local_path,
                    "holder_publish_record_id": holder.id,
                    "holder_category_key": holder.category_key,
                })),
            )
            .await;
        PublishStoreLocalOutcome {
            publish_record_id,
            status: PublishStoreLocalStatus::Failed {
                error_kind: LOCAL_PATH_CONFLICT.to_string(),
            },
            local_path: None,
            item_count,
        }
    }

    /// The advance of a target that writes no local file.
    #[allow(clippy::too_many_arguments)]
    async fn advance_without_local_file(
        &self,
        publish_record_id: i64,
        owner: &str,
        local_only: bool,
        promote_article_ids: Vec<i64>,
        extras: PublishAdvanceExtras,
        item_count: u32,
        now: OffsetDateTime,
        emitter: &RunEventEmitter<'_>,
    ) -> PublishStoreLocalOutcome {
        let outcome = |status| PublishStoreLocalOutcome {
            publish_record_id,
            status,
            local_path: None,
            item_count,
        };
        if local_only {
            match self
                .ctx
                .publish_record_repo
                .release_terminal_advance_with_articles(
                    publish_record_id,
                    owner,
                    PublishState::Rendered,
                    PublishState::PublishedLocal,
                    PublishTimestampField::LocalStoredAt,
                    promote_article_ids,
                    extras,
                    now,
                )
                .await
            {
                Ok(TerminalAdvanceOutcome {
                    status: TerminalAdvanceStatus::Advanced,
                }) => {
                    emitter
                        .emit(
                            "publish_succeeded",
                            "info",
                            Some("publish_record"),
                            Some(publish_record_id),
                            "published locally",
                            Some(json!({
                                "phase": "store_local",
                                "mode": "local_only",
                                "item_count": item_count
                            })),
                        )
                        .await;
                    outcome(PublishStoreLocalStatus::PublishedLocal)
                }
                Ok(TerminalAdvanceOutcome {
                    status: TerminalAdvanceStatus::PublishRecordConflict,
                }) => outcome(PublishStoreLocalStatus::Conflicted),
                Ok(TerminalAdvanceOutcome {
                    status: TerminalAdvanceStatus::ArticleStateConflict { article_id },
                }) => outcome(PublishStoreLocalStatus::ArticleConflict { article_id }),
                Err(error) => outcome(PublishStoreLocalStatus::Failed {
                    error_kind: error.error_kind().to_string(),
                }),
            }
        } else {
            match self
                .ctx
                .publish_record_repo
                .release_advance(
                    publish_record_id,
                    owner,
                    PublishState::Rendered,
                    PublishState::StoredLocal,
                    PublishTimestampField::LocalStoredAt,
                    now,
                    extras,
                )
                .await
            {
                Ok(true) => outcome(PublishStoreLocalStatus::StoredLocal),
                Ok(false) => outcome(PublishStoreLocalStatus::Conflicted),
                Err(error) => outcome(PublishStoreLocalStatus::Failed {
                    error_kind: error.error_kind().to_string(),
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(local_path: &str) -> PendingRenameLeft {
        PendingRenameLeft {
            publish_record_id: 7,
            local_path: Some(local_path.to_string()),
            temp_path: "/out/.rss-ai-news.t.tmp".to_string(),
            reason: RenameLeftReason::ReportMissing,
        }
    }

    /// R20-3: the `report_missing` hint is a command an operator copies, so
    /// the path is one shell word: single-quoted, `'` written `'\''`. A path
    /// with a space, `$`, a backquote, `\`, `'` or non-ASCII reaches
    /// `rebuild-report` as itself.
    #[test]
    fn the_rebuild_hint_quotes_the_path() {
        assert_eq!(
            missing("out/L'équipe/$5 `x` a\\b.md")
                .rebuild_hint()
                .as_deref(),
            Some(
                "rss-ai-news rebuild-report --publish-id 7 --output 'out/L'\\''équipe/$5 `x` a\\b.md'"
            )
        );
        assert_eq!(
            missing("out/ai/20261201.md").rebuild_hint().as_deref(),
            Some("rss-ai-news rebuild-report --publish-id 7 --output 'out/ai/20261201.md'")
        );
    }

    /// R20-3: `shell_word` gives one POSIX shell word for plain, space, `$5`,
    /// backquote, backslash, `'` and non-ASCII values (checked by letting
    /// `/bin/sh` print the word back), and nothing for a control character.
    #[test]
    fn a_shell_word_is_read_back_as_itself() {
        let values = [
            "out/ai/2026/20261201.md",
            "out/a b.md",
            "out/AI$5/x.md",
            "out/a`id`b.md",
            "out/a\\b.md",
            "out/L'équipe.md",
            "out/é.md",
            "'",
            "",
        ];
        for value in values {
            let word = shell_word(value).unwrap();
            assert!(word.starts_with('\'') && word.ends_with('\''), "{word}");
            #[cfg(unix)]
            {
                let printed = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(format!("printf '%s' {word}"))
                    .output()
                    .unwrap();
                assert!(printed.status.success(), "{word}");
                assert_eq!(String::from_utf8(printed.stdout).unwrap(), value, "{word}");
            }
        }
        assert_eq!(shell_word("L'équipe").as_deref(), Some("'L'\\''équipe'"));
        for control in ["a\tb", "a\nb", "a\rb", "a\u{7f}b"] {
            assert_eq!(shell_word(control), None, "{control:?}");
        }
    }

    /// R20-3: a path registered before T2 with a control character gets no
    /// command (no control character is printed raw): the hint says to stop
    /// and hand off.
    #[test]
    fn the_rebuild_hint_gives_no_command_for_a_path_with_a_control_character() {
        let hint = missing("out/ai\t/20261201.md").rebuild_hint().unwrap();

        assert!(!hint.chars().any(char::is_control), "{hint:?}");
        assert!(!hint.contains("rebuild-report --publish-id"), "{hint}");
        assert!(hint.contains("stop and hand off"), "{hint}");
    }
}
