//! [`PublishFlow`] 的 freeze 阶段：select 候选 → 冻结快照 → 写 publish_items。
//!
//! `fail_claimed` / 共享 helper 在 [`super`]（父模块私有项，子模块可见）。

use rss_ai_news_domain::dto::publish::PublishRequest;
use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_report::{
    SelectionConfig, SnapshotConfig, freeze as snapshot_freeze, load_candidates, to_storage_items,
};
use rss_ai_news_storage::{
    ClaimRequest, FreezeSnapshotOutcome, FreezeSnapshotStatus, build_owner_id, lease_expires_at,
};
use serde_json::json;
use time::{Duration, OffsetDateTime};

use super::PublishFlow;
use super::dto::{PublishFreezeOptions, PublishFreezeOutcome, PublishFreezeStatus};
use crate::events::RunEventEmitter;
use crate::flows::screening::ScreeningPlan;

const PHASE: &str = "freeze";

impl PublishFlow {
    pub async fn freeze(&self, opts: PublishFreezeOptions) -> PublishFreezeOutcome {
        self.freeze_record_inner(None, opts, None).await
    }

    pub async fn freeze_record(
        &self,
        publish_record_id: i64,
        opts: PublishFreezeOptions,
    ) -> PublishFreezeOutcome {
        self.freeze_record_inner(Some(publish_record_id), opts, None)
            .await
    }

    pub async fn freeze_screened_record(
        &self,
        publish_record_id: i64,
        opts: PublishFreezeOptions,
        screening: &ScreeningPlan,
    ) -> PublishFreezeOutcome {
        self.freeze_record_inner(Some(publish_record_id), opts, Some(screening))
            .await
    }

    async fn freeze_record_inner(
        &self,
        publish_record_id: Option<i64>,
        opts: PublishFreezeOptions,
        screening: Option<&ScreeningPlan>,
    ) -> PublishFreezeOutcome {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };
        emitter
            .emit(
                "publish_started",
                "info",
                None,
                None,
                "publish freeze run started",
                Some(json!({ "phase": "freeze", "category": opts.category_key })),
            )
            .await;

        // W15 §5：首次 claim 前执行一次 ① reclaim + ② sweep（顺序固定，best-effort）。
        self.run_publish_maintenance(&emitter).await;
        // B1 (R6): decide this category's failed-unknown records before the
        // claim and selection, so the articles of a record whose report never
        // landed are selectable in this very freeze. Never fails the freeze.
        self.settle_failed_unknown(
            &opts.category_key,
            opts.path_template.as_deref(),
            opts.candidate_window_hours,
            &emitter,
        )
        .await;

        let until = OffsetDateTime::now_utc();
        let since = published_since(until, opts.candidate_window_hours);
        // Before claiming: a wait consumes neither a lease nor an attempt.
        // Use the exact candidate window and keep retries of frozen records
        // independent of changes to today's screening queue.
        if opts.ai_enabled
            && let (Some(plan), Some(id)) = (screening, publish_record_id)
        {
            let status = match plan.holds_report(&opts.category_key, since, until).await {
                Ok(false) => None,
                Ok(true) => Some(PublishFreezeStatus::ScreeningPending),
                Err(error) => {
                    tracing::error!("cannot check screening progress: {error}");
                    Some(PublishFreezeStatus::Failed {
                        error_kind: error.error_kind().into(),
                    })
                }
            };
            if let Some(status) = status {
                emitter
                    .emit(
                        "publish_skipped",
                        "warn",
                        Some("publish_record"),
                        Some(id),
                        "screening incomplete; retry this report after decision-run and ai-run",
                        Some(json!({
                            "phase": PHASE, "category": opts.category_key,
                            "status": format!("{status:?}")
                        })),
                    )
                    .await;
                return PublishFreezeOutcome {
                    publish_record_id: id,
                    status,
                    item_count: 0,
                };
            }
        }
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
            // The category is part of the claim (R3F-S15): selection below is
            // for `opts.category_key`, and a mismatched call must not claim —
            // or, if interrupted, charge — another category's record.
            self.ctx
                .publish_record_repo
                .claim_pending_for_freeze_by_id_in_category(
                    &claim,
                    publish_record_id,
                    &opts.category_key,
                )
                .await
        } else {
            // Selection below is for `opts.category_key`; claiming another
            // category's record would freeze these articles into it (R1-P-S15).
            self.ctx
                .publish_record_repo
                .claim_pending_for_freeze_in_category(&claim, &opts.category_key)
                .await
        };
        let claimed = match claimed_result {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!("claim publish records failed: {error}");
                return PublishFreezeOutcome {
                    publish_record_id: 0,
                    status: PublishFreezeStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    item_count: 0,
                };
            }
        };
        let claimed = match claimed.into_iter().next() {
            Some(claimed) => claimed,
            None => {
                if let Some(publish_record_id) = publish_record_id
                    && let Some(status) = self
                        .by_id_category_mismatch(publish_record_id, &opts.category_key, &emitter)
                        .await
                {
                    return PublishFreezeOutcome {
                        publish_record_id,
                        status,
                        item_count: 0,
                    };
                }
                emitter
                    .emit(
                        "publish_completed",
                        "info",
                        None,
                        None,
                        "no publish records to freeze",
                        Some(json!({ "phase": "freeze", "claimed": 0 })),
                    )
                    .await;
                return PublishFreezeOutcome {
                    publish_record_id: 0,
                    status: PublishFreezeStatus::NothingToClaim,
                    item_count: 0,
                };
            }
        };

        let request = PublishRequest {
            category_key: opts.category_key.clone(),
            report_date: claimed.report_date.clone(),
            target_timezone: claimed.target_timezone.clone(),
            render_version_id: claimed.render_version,
            selection_policy_version_id: claimed.selection_policy_version,
            published_since: since,
            published_until: until,
            max_items: opts.max_items,
            min_importance_score: opts.min_importance_score,
            include_unscored: opts.include_unscored,
        };
        let candidates = match load_candidates(
            self.ctx.publish_item_repo.as_ref(),
            &request,
            &SelectionConfig {
                ai_enabled: opts.ai_enabled,
            },
        )
        .await
        {
            Ok(candidates) => candidates,
            Err(error) => {
                self.fail_claimed(claimed.id, &owner, &error, PHASE, now, &emitter)
                    .await;
                return PublishFreezeOutcome {
                    publish_record_id: claimed.id,
                    status: PublishFreezeStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    item_count: 0,
                };
            }
        };

        if candidates.is_empty() {
            // No candidates yet is not a failure: the record goes back to
            // claimable `pending` (attempt refunded) so a later run of the same
            // day can still publish once articles arrive. Only a successful
            // release may be reported as SnapshotEmpty.
            let status = match self
                .ctx
                .publish_record_repo
                .release_empty_snapshot(claimed.id, &owner, now)
                .await
            {
                Ok(true) => PublishFreezeStatus::SnapshotEmpty,
                Ok(false) => {
                    tracing::warn!(
                        publish_record_id = claimed.id,
                        "empty snapshot release lost the lease"
                    );
                    PublishFreezeStatus::Conflicted
                }
                Err(error) => {
                    tracing::error!(
                        publish_record_id = claimed.id,
                        "empty snapshot release failed: {error}"
                    );
                    PublishFreezeStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    }
                }
            };
            if status == PublishFreezeStatus::SnapshotEmpty {
                emitter
                    .emit(
                        "publish_skipped",
                        "info",
                        Some("publish_record"),
                        Some(claimed.id),
                        "no publish candidates; record kept pending",
                        Some(json!({ "phase": "freeze", "error_kind": "snapshot_empty" })),
                    )
                    .await;
            }
            return PublishFreezeOutcome {
                publish_record_id: claimed.id,
                status,
                item_count: 0,
            };
        }

        let promote_ids = candidates
            .iter()
            .filter(|candidate| candidate.article_ai_result_id.is_none())
            .map(|candidate| candidate.article_id)
            .collect::<Vec<_>>();

        let frozen = match snapshot_freeze(
            candidates,
            &SnapshotConfig {
                excerpt_max_chars: opts.excerpt_max_chars,
            },
        ) {
            Ok(frozen) => frozen,
            Err(error) => {
                self.fail_claimed(claimed.id, &owner, &error, PHASE, now, &emitter)
                    .await;
                return PublishFreezeOutcome {
                    publish_record_id: claimed.id,
                    status: PublishFreezeStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    item_count: 0,
                };
            }
        };

        let item_count = frozen.len() as u32;
        let storage_items = to_storage_items(&frozen);
        let result = self
            .ctx
            .publish_item_repo
            .freeze_snapshot(
                claimed.id,
                &owner,
                storage_items,
                promote_ids,
                OffsetDateTime::now_utc(),
            )
            .await;

        match result {
            Ok(FreezeSnapshotOutcome {
                status: FreezeSnapshotStatus::Frozen,
                item_ids,
            }) => {
                emitter
                    .emit(
                        "publish_succeeded",
                        "info",
                        Some("publish_record"),
                        Some(claimed.id),
                        "snapshot frozen",
                        Some(json!({ "phase": "freeze", "item_count": item_ids.len() })),
                    )
                    .await;
                PublishFreezeOutcome {
                    publish_record_id: claimed.id,
                    status: PublishFreezeStatus::Frozen,
                    item_count,
                }
            }
            Ok(FreezeSnapshotOutcome {
                status: FreezeSnapshotStatus::PublishRecordConflict,
                ..
            }) => PublishFreezeOutcome {
                publish_record_id: claimed.id,
                status: PublishFreezeStatus::Conflicted,
                item_count: 0,
            },
            Ok(FreezeSnapshotOutcome {
                status: FreezeSnapshotStatus::ArticleStateConflict { article_id },
                ..
            }) => {
                let message =
                    format!("article {article_id} is no longer persisted or ready_for_publish");
                self.release_article_conflict(
                    claimed.id,
                    &owner,
                    article_id,
                    &message,
                    "article_state_conflict",
                    &emitter,
                )
                .await
            }
            Ok(FreezeSnapshotOutcome {
                status:
                    FreezeSnapshotStatus::ArticleOwnershipConflict {
                        article_id,
                        owner_record_id,
                    },
                ..
            }) => {
                let message = format!(
                    "article {article_id} is already in active publish record {owner_record_id}"
                );
                self.release_article_conflict(
                    claimed.id,
                    &owner,
                    article_id,
                    &message,
                    super::OWNERSHIP_CONFLICT_KIND,
                    &emitter,
                )
                .await
            }
            Err(error) => {
                // The freeze transaction rolled back; a transient storage error
                // keeps the record `pending` (budgeted retry), not `failed`.
                self.release_classified_failure(claimed.id, &owner, &error, PHASE, now, &emitter)
                    .await;
                PublishFreezeOutcome {
                    publish_record_id: claimed.id,
                    status: PublishFreezeStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    item_count: 0,
                }
            }
        }
    }
}

impl PublishFlow {
    /// The freeze transaction rolled back because an article was taken by
    /// another snapshot or changed state after selection (ADR 0012). Nothing
    /// was written; release the lease at once (never hold it on a conflict)
    /// and refund the claim, so the next run re-selects without that article.
    async fn release_article_conflict(
        &self,
        publish_record_id: i64,
        owner: &str,
        article_id: i64,
        message: &str,
        kind: &str,
        emitter: &RunEventEmitter<'_>,
    ) -> PublishFreezeOutcome {
        let released = self
            .ctx
            .publish_record_repo
            .release_freeze_conflict(
                publish_record_id,
                owner,
                message,
                kind,
                OffsetDateTime::now_utc(),
            )
            .await;
        match &released {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(publish_record_id, "freeze conflict release lost the lease")
            }
            Err(error) => tracing::warn!(
                publish_record_id,
                ?error,
                "freeze conflict release failed; lease recovery remains available"
            ),
        }
        emitter
            .emit(
                "publish_failed",
                "warn",
                Some("publish_record"),
                Some(publish_record_id),
                message,
                Some(json!({
                    "phase": PHASE,
                    "error_kind": kind,
                    "article_id": article_id,
                    "released": matches!(released, Ok(true)),
                })),
            )
            .await;
        PublishFreezeOutcome {
            publish_record_id,
            status: PublishFreezeStatus::ArticleConflict { article_id },
            item_count: 0,
        }
    }

    /// R3F-S15: the by-id claim (which filters by category) found nothing.
    /// A read-only lookup tells a record of another category — refused as
    /// `category_mismatch`, whether it is claimable or leased right now —
    /// from one that is simply not claimable (`None`: nothing to claim). The
    /// record itself is never touched.
    async fn by_id_category_mismatch(
        &self,
        publish_record_id: i64,
        category_key: &str,
        emitter: &RunEventEmitter<'_>,
    ) -> Option<PublishFreezeStatus> {
        let record = match self
            .ctx
            .publish_record_repo
            .find_by_id(publish_record_id)
            .await
        {
            Ok(record) => record?,
            Err(error) => {
                tracing::warn!(
                    publish_record_id,
                    ?error,
                    "publish record lookup after an empty by-id claim failed"
                );
                return None;
            }
        };
        if record.category_key == category_key {
            return None;
        }
        let message = format!(
            "publish record {publish_record_id} belongs to category {:?}, not {category_key:?}",
            record.category_key
        );
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": PHASE,
                    "error_kind": "category_mismatch",
                    "claimed": false,
                })),
            )
            .await;
        Some(PublishFreezeStatus::Failed {
            error_kind: "category_mismatch".to_string(),
        })
    }
}

/// Start of the publish candidate window: `now - candidate_window_hours`, and
/// `0` = no window (everything is eligible). Shared with ai-run's fresh share
/// (`flows/ai_run`, plan/03 §5.1) so both stages use one eligibility clock.
pub(crate) fn published_since(now: OffsetDateTime, window_hours: u32) -> OffsetDateTime {
    if window_hours == 0 {
        OffsetDateTime::UNIX_EPOCH
    } else {
        now - Duration::hours(i64::from(window_hours))
    }
}
