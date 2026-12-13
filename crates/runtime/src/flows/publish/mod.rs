//! publish flow：把 ready_for_publish 的文章 freeze→render→store_local→remote
//! 多阶段编排落地。
//!
//! 按阶段拆分为子模块，各自 `impl PublishFlow`：
//! `freeze` / `render` / `store_local` / `remote`；DTO 见 `dto`，
//! 经 `pub use dto::*` 保持对外 API 路径不变。本文件保留入口
//! （`new` / `build_idempotency_key` / `init`）、`PublishFlow` 本体，以及跨阶段
//! 共享的 `fail_claimed`（失败回收）与 `render_templates_from_ctx`（模板装配）
//! ——后两者为父模块私有项，子模块据 Rust 可见性规则可直接访问。

use std::sync::Arc;

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_report::{RenderTemplates, ReportError};
use rss_ai_news_storage::{NewPublishRecord, PublishState};
use serde_json::json;
use time::{Duration, OffsetDateTime, UtcOffset};

use crate::context::PublishDeps;
use crate::events::RunEventEmitter;
use crate::flows::maintenance::emit_maintenance_outcome;

mod artifact;
mod audit;
mod dto;
mod freeze;
mod install;
pub(crate) use freeze::published_since;
mod paths;
mod remote;
mod render;
mod report_date;
mod resume;
mod rule_versions;
mod settle;
mod store_local;

pub use audit::{
    AuditAction, AuditConfirm, AuditConfirmation, AuditEvidence, AuditPlan, AuditRecord,
    AuditRefusal, AuditRequest, CandidateSighting, PathEvidence, PreparedAudit,
};
pub use dto::*;
pub use paths::{ReportPathSpec, check_report_path_collisions};
pub use report_date::default_report_date;
pub use resume::PublishResumeReceipt;
pub use rule_versions::{ForceRenderTrace, PublishRuleVersions, bootstrap_publish_rule_versions};
pub use store_local::{PendingRenameLeft, RenameLeftReason};

pub struct PublishFlow {
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
    ctx: Arc<PublishDeps>,
    /// R8 P9: per target identity, when the settle may look again after a
    /// rate limit — shared by every category of this flow (one top-level
    /// run).
    settle_cooldowns: std::sync::Mutex<std::collections::HashMap<String, time::OffsetDateTime>>,
}

/// `last_error_kind` of an article held by another active snapshot, shared by
/// the freeze re-check and the pre-write guard (ADR 0012 §2).
const OWNERSHIP_CONFLICT_KIND: &str = "article_owned_by_active_snapshot";

/// Result of [`PublishFlow::guard_snapshot_ownership`].
enum OwnershipGuard {
    Clear,
    /// Released: another snapshot keeps `article_id`; nothing was written.
    Conflict {
        article_id: i64,
    },
    /// The lookup failed and the claim was released by classification.
    Failed {
        error_kind: String,
    },
}

fn render_templates_from_ctx(ctx: &PublishDeps, path_template: Option<&str>) -> RenderTemplates {
    let template = &ctx.template;
    RenderTemplates {
        path_template: path_template
            .filter(|path_template| !path_template.trim().is_empty())
            .unwrap_or(&template.path_template)
            .to_string(),
        frontmatter_template: template.frontmatter_template.clone(),
        report_template: template.report_template.clone(),
        item_template: template.item_template.clone(),
    }
}

/// The report's `generated_at`, fixed once by the first render and persisted
/// as `publish_records.rendered_at`: UTC, truncated to whole microseconds, the
/// finest precision both backends return unchanged (PostgreSQL `timestamptz`
/// is microseconds; SQLite keeps the text as written). A value that survives
/// the round trip is what lets store_local, remote retries and rebuild-report
/// re-render byte-identical Markdown.
fn report_timestamp(at: OffsetDateTime) -> OffsetDateTime {
    let at = at.to_offset(UtcOffset::UTC);
    at - Duration::nanoseconds(i64::from(at.nanosecond() % 1_000))
}

/// Timestamp for re-rendering an already rendered record: the persisted
/// `rendered_at`; the caller's value only for a record that has none.
fn rendered_timestamp(
    rendered_at: Option<OffsetDateTime>,
    caller: OffsetDateTime,
) -> OffsetDateTime {
    rendered_at.unwrap_or(caller)
}

impl PublishFlow {
    /// Scheduled publication and explicit maintenance only. A named recovery
    /// must never retire the very record the operator is trying to resume.
    pub async fn retire_stale_snapshots(
        &self,
        category: &str,
        timezone: &str,
        hours: std::num::NonZeroU32,
        scheduled_date: Option<&str>,
    ) -> Result<Vec<i64>, crate::RuntimeError> {
        let now = OffsetDateTime::now_utc();
        let today = default_report_date(now, timezone)?;
        // Preflight fixes a report day for the entire run. If maintenance
        // crosses midnight, that day still belongs to this publication.
        let before = scheduled_date.map_or(today.as_str(), |date| date.min(today.as_str()));
        let cutoff = now.saturating_sub(time::Duration::hours(i64::from(hours.get())));
        let ids = self
            .ctx
            .publish_record_repo
            .retire_stale_snapshots(category, timezone, before, cutoff, now)
            .await?;
        if !ids.is_empty() {
            let emitter = RunEventEmitter {
                run_id: &self.ctx.run.run_id,
                stage: "publish",
                repo: self.ctx.event_repo.as_ref(),
            };
            emitter
                .emit(
                    "stale_snapshots_retired",
                    "warn",
                    None,
                    None,
                    "released idle snapshots before delivery",
                    Some(serde_json::json!({"category":category, "ids":ids,"hours":hours.get()})),
                )
                .await;
        }
        Ok(ids)
    }

    pub fn with_metrics(
        mut self,
        metrics: Option<rss_ai_news_observability::SharedMetrics>,
    ) -> Self {
        self.metrics = metrics;
        self
    }

    pub fn new(ctx: Arc<PublishDeps>) -> Self {
        Self {
            ctx,
            metrics: None,
            settle_cooldowns: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn build_idempotency_key(
        category_key: &str,
        report_date: &str,
        render_version: i64,
    ) -> String {
        format!("{category_key}-{report_date}-v{render_version}")
    }

    pub async fn init(
        &self,
        opts: PublishInitOptions,
    ) -> Result<PublishInitOutcome, crate::RuntimeError> {
        self.init_inner(opts, None).await
    }

    pub async fn init_with_render_options(
        &self,
        opts: PublishInitOptions,
        render: &PublishRenderOptions,
    ) -> Result<PublishInitOutcome, crate::RuntimeError> {
        let inputs = artifact::FrozenPublishInputs::capture(&self.ctx, &opts, render)?;
        self.init_inner(opts, Some(inputs)).await
    }

    async fn init_inner(
        &self,
        opts: PublishInitOptions,
        inputs: Option<String>,
    ) -> Result<PublishInitOutcome, crate::RuntimeError> {
        let key =
            Self::build_idempotency_key(&opts.category_key, &opts.report_date, opts.render_version);
        let new_record = NewPublishRecord {
            idempotency_key: key.clone(),
            category_key: opts.category_key,
            report_date: opts.report_date,
            target_timezone: opts.target_timezone,
            render_version: opts.render_version,
            selection_policy_version: opts.selection_policy_version,
            remote_target: opts.remote_target,
        };
        let repo = &self.ctx.publish_record_repo;
        let id = match inputs {
            Some(inputs) => repo.create_if_new_with_inputs(&new_record, &inputs).await?,
            None => repo.create_if_new(&new_record).await?,
        };
        match id {
            Some(id) => Ok(PublishInitOutcome::Created {
                publish_record_id: id,
            }),
            None => {
                let existing = self
                    .ctx
                    .publish_record_repo
                    .find_by_idempotency_key(&key)
                    .await?
                    .ok_or_else(|| {
                        crate::RuntimeError::Config(format!(
                            "idempotency_key {key} disappeared after conflict"
                        ))
                    })?;
                Ok(PublishInitOutcome::AlreadyExists {
                    publish_record_id: existing.id,
                    state: existing.state,
                })
            }
        }
    }

    /// R9 Q6: the publish maintenance (lease reclaim, exhausted sweep and
    /// the pending local renames) for a caller that may run no stage
    /// (`publish` / `publish-all` on a record already terminal): run first,
    /// so a same-day rerun still completes the pending local renames.
    pub async fn run_maintenance(&self) {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };
        self.run_publish_maintenance(&emitter).await;
    }

    /// W15 §5：publish_records 的启动期 maintenance（① reclaim + ② sweep，
    /// 顺序固定，best-effort）。publish CLI 支持断点续跑，freeze / render /
    /// store_local / publish_remote（单条与 batch）任一阶段都可能是本次 run
    /// 对 publish_records 的首次 claim，故每个阶段入口各执行一次（codex
    /// W15-P4 复审）。幂等、count=0 静默，同 run 内重复无害。
    async fn run_publish_maintenance(
        &self,
        emitter: &RunEventEmitter<'_>,
    ) -> store_local::RenamePass {
        let now = OffsetDateTime::now_utc();
        let reclaimed = self
            .ctx
            .publish_record_repo
            .reclaim_expired_leases(now)
            .await;
        let swept = self
            .ctx
            .publish_record_repo
            .terminalize_exhausted(self.ctx.retry.publish_max_attempts, now)
            .await;
        emit_maintenance_outcome(
            emitter,
            self.metrics.as_deref(),
            "publish_records",
            reclaimed,
            Some(swept),
        )
        .await;
        // R8 D2: local stores whose rename was cut off.
        self.complete_pending_renames(emitter).await
    }

    /// Releases a claimed record after a stage failure, by classification:
    /// retryable errors (e.g. a transient [`rss_ai_news_storage::StorageError`]
    /// wrapped in [`ReportError::Storage`]) keep the stage state and are charged
    /// to the current stage's retry budget (ADR 0012, folded to `failed` in SQL once
    /// exhausted); everything else is a permanent `failed`. A transient DB blip
    /// must never become the day's terminal verdict, because the idempotency
    /// key would then return the failed record on every later run.
    ///
    /// `&dyn ClassifiedError` lets report, storage and publish errors share one
    /// release path without a generic per call site.
    async fn release_classified_failure(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &dyn ClassifiedError,
        phase: &'static str,
        now: OffsetDateTime,
        emitter: &RunEventEmitter<'_>,
    ) {
        let message = error.display_user();
        let retryable = error.is_retryable();
        let mut budget_exhausted = false;
        let release_result = if retryable {
            self.ctx
                .publish_record_repo
                .release_retryable_failure(
                    publish_record_id,
                    owner,
                    &message,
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
                    &message,
                    error.error_kind(),
                    // R6: candidates are kept; a non-empty set makes
                    // the record failed-unknown (final-kind rule).
                    rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
                    now,
                )
                .await
        };
        if let Err(persist_err) = release_result {
            tracing::warn!(
                publish_record_id,
                phase,
                retryable,
                ?persist_err,
                "release_*_failure 持久化失败；lease 回收仍可兜底（F15-fix4）"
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
                    "phase": phase,
                    "error_kind": error.error_kind(),
                    "retryable": retryable,
                    "budget_exhausted": budget_exhausted,
                })),
            )
            .await;
    }

    /// P-B1: before a stage writes externally (local file, GitHub), make sure
    /// no winning snapshot also holds one of this record's articles (only
    /// pre-0008 data can contain such a pair). On a conflict the lease is
    /// released at once, the claim refunded and the stage state kept; nothing
    /// is written. A lookup error is released by its classification.
    ///
    /// `unverified_write`: the record's previous remote attempt ended
    /// `remote_write_unverified` (R4-1). Its earlier write may have landed,
    /// so a retryable lookup error is released without charging the stage
    /// and both exits keep that `last_error_kind`, so the next claim still
    /// starts with the read-only HEAD check.
    async fn guard_snapshot_ownership(
        &self,
        publish_record_id: i64,
        owner: &str,
        state: PublishState,
        unverified_write: bool,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) -> OwnershipGuard {
        let now = OffsetDateTime::now_utc();
        let conflict = match self
            .ctx
            .publish_item_repo
            .find_snapshot_ownership_conflict(publish_record_id)
            .await
        {
            Ok(None) => return OwnershipGuard::Clear,
            Ok(Some(conflict)) => conflict,
            Err(error) if unverified_write && error.is_retryable() => {
                self.release_unverified_recovery(
                    publish_record_id,
                    owner,
                    &error,
                    remote::EARLIER_WRITE_UNVERIFIED,
                    rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
                    phase,
                    emitter,
                )
                .await;
                return OwnershipGuard::Failed {
                    error_kind: rss_ai_news_publish::REMOTE_WRITE_UNVERIFIED_KIND.to_string(),
                };
            }
            Err(error) => {
                self.release_classified_failure(
                    publish_record_id,
                    owner,
                    &error,
                    phase,
                    now,
                    emitter,
                )
                .await;
                return OwnershipGuard::Failed {
                    error_kind: error.error_kind().to_string(),
                };
            }
        };
        let message = format!(
            "article {} is also in publish record {}, which keeps it; record {publish_record_id} \
             stops before writing (fail one of the two records to resolve)",
            conflict.article_id, conflict.owner_record_id
        );
        let released = self
            .ctx
            .publish_record_repo
            .release_ownership_conflict(
                publish_record_id,
                owner,
                state,
                &message,
                if unverified_write {
                    rss_ai_news_publish::REMOTE_WRITE_UNVERIFIED_KIND
                } else {
                    OWNERSHIP_CONFLICT_KIND
                },
                now,
            )
            .await;
        match &released {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                publish_record_id,
                "ownership conflict release lost the lease"
            ),
            Err(error) => tracing::warn!(
                publish_record_id,
                ?error,
                "ownership conflict release failed; lease recovery remains available"
            ),
        }
        emitter
            .emit(
                "publish_failed",
                "warn",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": phase,
                    "error_kind": OWNERSHIP_CONFLICT_KIND,
                    "article_id": conflict.article_id,
                    "owner_record_id": conflict.owner_record_id,
                    "released": matches!(released, Ok(true)),
                    "earlier_write_unverified": unverified_write,
                })),
            )
            .await;
        OwnershipGuard::Conflict {
            article_id: conflict.article_id,
        }
    }

    async fn fail_claimed(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &ReportError,
        phase: &'static str,
        now: OffsetDateTime,
        emitter: &RunEventEmitter<'_>,
    ) {
        self.release_classified_failure(publish_record_id, owner, error, phase, now, emitter)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_timestamp_is_utc_and_truncated_to_whole_microseconds() {
        let at = OffsetDateTime::from_unix_timestamp_nanos(1_763_700_000_123_456_789)
            .unwrap()
            .to_offset(UtcOffset::from_hms(8, 0, 0).unwrap());

        let normalized = report_timestamp(at);

        assert_eq!(normalized.offset(), UtcOffset::UTC);
        assert_eq!(normalized.unix_timestamp_nanos(), 1_763_700_000_123_456_000);
        assert_eq!(report_timestamp(normalized), normalized, "idempotent");
    }
}
