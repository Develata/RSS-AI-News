use std::sync::Arc;

use rss_ai_news_storage::{
    NewAiResult, RepairPublishSkippedOutcome, RepairPublishSkippedRequest, ResetFailedFilter,
};
use serde_json::json;
use time::OffsetDateTime;

use crate::context::BackfillDeps;
use crate::error::RuntimeError;
use crate::events::RunEventEmitter;

#[derive(Debug, Clone, Default)]
pub struct BackfillExtractOptions {
    pub date_from: Option<OffsetDateTime>,
    pub date_to: Option<OffsetDateTime>,
    /// DR-S4: also recover the window's legacy `discovered` entries
    /// (`--include-legacy-discovered`); off for a routine extract backfill.
    pub include_legacy_discovered: bool,
    /// DR-S7b: only this category's entries (`--category`); `None` = all.
    pub category_key: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BackfillExtractSummary {
    pub examined: u32,
    /// Entries moved back to `pending_fetch` (`failed` plus `discovered_reset`).
    pub reset: u32,
    /// DR-S4: legacy `discovered` entries recovered to `pending_fetch`.
    pub discovered_reset: u32,
    /// DR-S4: legacy `discovered` entries the guard left in place.
    pub discovered_skipped: u32,
}

#[derive(Debug, Clone)]
pub struct BackfillAiOptions {
    /// DR-S7: only this category's articles get a task (the CLI's
    /// `--category`, or the single configured category).
    pub category_key: String,
    pub date_from: Option<OffsetDateTime>,
    pub date_to: Option<OffsetDateTime>,
    pub batch_size: u32,
    pub new_prompt_version_tag: String,
    pub new_prompt_version_sha256: String,
    pub new_prompt_version_description: String,
    pub model_id: String,
    pub output_schema_version: i64,
}

/// DR-S6b: `backfill --target ai --repair-publish-skipped`.
#[derive(Debug, Clone)]
pub struct RepairPublishSkippedOptions {
    pub category_key: String,
    pub date_from: Option<OffsetDateTime>,
    pub date_to: Option<OffsetDateTime>,
    /// The category's effective `min_importance_score`.
    pub min_importance_score: i32,
}

#[derive(Debug, Clone, Default)]
pub struct BackfillAiSummary {
    pub new_prompt_version_id: i64,
    pub articles_scanned: u32,
    pub ai_tasks_inserted: u32,
    pub ai_tasks_conflict: u32,
}

pub struct BackfillFlow {
    ctx: Arc<BackfillDeps>,
}

impl BackfillFlow {
    pub fn new(ctx: Arc<BackfillDeps>) -> Self {
        Self { ctx }
    }

    pub async fn extract(
        &self,
        opts: BackfillExtractOptions,
    ) -> Result<BackfillExtractSummary, RuntimeError> {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "backfill",
            repo: self.ctx.event_repo.as_ref(),
        };
        emitter
            .emit(
                "run_started",
                "info",
                None,
                None,
                "backfill extract started",
                Some(json!({
                    "target": "extract",
                    "include_legacy_discovered": opts.include_legacy_discovered,
                    "category": opts.category_key,
                })),
            )
            .await;

        let outcome = self
            .ctx
            .feed_entry_repo
            .reset_failed_in_window(&ResetFailedFilter {
                date_from: opts.date_from,
                date_to: opts.date_to,
                include_legacy_discovered: opts.include_legacy_discovered,
                category_key: opts.category_key.clone(),
            })
            .await?;

        emitter
            .emit(
                "run_completed",
                "info",
                None,
                None,
                "backfill extract completed",
                Some(json!({
                    "examined": outcome.examined,
                    "reset": outcome.reset,
                    "discovered_reset": outcome.discovered_reset,
                    "discovered_skipped": outcome.discovered_skipped,
                })),
            )
            .await;
        Ok(BackfillExtractSummary {
            examined: outcome.examined,
            reset: outcome.reset,
            discovered_reset: outcome.discovered_reset,
            discovered_skipped: outcome.discovered_skipped,
        })
    }

    /// DR-S6b one-time repair: re-derive the category's historical
    /// `publish_skipped` articles that already have a kept result (no AI
    /// call, no new task). See `ArticleAiResultRepository::repair_publish_skipped`.
    pub async fn repair_publish_skipped(
        &self,
        opts: RepairPublishSkippedOptions,
    ) -> Result<RepairPublishSkippedOutcome, RuntimeError> {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "backfill",
            repo: self.ctx.event_repo.as_ref(),
        };
        emitter
            .emit(
                "run_started",
                "info",
                None,
                None,
                "backfill ai repair-publish-skipped started",
                Some(json!({
                    "target": "ai",
                    "repair_publish_skipped": true,
                    "category": opts.category_key,
                    "min_importance_score": opts.min_importance_score,
                })),
            )
            .await;
        let outcome = self
            .ctx
            .ai_result_repo
            .repair_publish_skipped(&RepairPublishSkippedRequest {
                category_key: opts.category_key,
                date_from: opts.date_from,
                date_to: opts.date_to,
                min_importance_score: opts.min_importance_score,
                now: OffsetDateTime::now_utc(),
            })
            .await?;
        emitter
            .emit(
                "run_completed",
                "info",
                None,
                None,
                "backfill ai repair-publish-skipped completed",
                Some(json!({
                    "examined": outcome.examined,
                    "to_ready_for_publish": outcome.to_ready_for_publish,
                    "to_ai_done": outcome.to_ai_done,
                })),
            )
            .await;
        Ok(outcome)
    }

    pub async fn ai(&self, opts: BackfillAiOptions) -> Result<BackfillAiSummary, RuntimeError> {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "backfill",
            repo: self.ctx.event_repo.as_ref(),
        };
        emitter
            .emit(
                "run_started",
                "info",
                None,
                None,
                "backfill ai started",
                Some(json!({ "target": "ai", "category": opts.category_key })),
            )
            .await;

        let prompt_version_id = self
            .ctx
            .rule_version_repo
            .get_or_create(
                "prompt",
                &opts.new_prompt_version_tag,
                &opts.new_prompt_version_description,
                &opts.new_prompt_version_sha256,
            )
            .await?;

        let mut summary = BackfillAiSummary {
            new_prompt_version_id: prompt_version_id,
            ..BackfillAiSummary::default()
        };
        let mut after_id = 0;
        let batch_size = opts.batch_size.max(1);

        loop {
            let rows = self
                .ctx
                .article_repo
                .list_in_window_for_backfill(
                    &opts.category_key,
                    opts.date_from,
                    opts.date_to,
                    batch_size,
                    after_id,
                )
                .await?;
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                after_id = row.article_id;
                summary.articles_scanned += 1;
                let item = NewAiResult {
                    article_id: row.article_id,
                    prompt_version: prompt_version_id,
                    output_schema_version: opts.output_schema_version,
                    model_id: opts.model_id.clone(),
                };
                // C3: a still-`persisted` article moves to `ai_pending` with its
                // task, so the task's success can advance it.
                if self
                    .ctx
                    .ai_result_repo
                    .insert_backfill_pending(&item, OffsetDateTime::now_utc())
                    .await?
                    .ai_result_id
                    .is_some()
                {
                    summary.ai_tasks_inserted += 1;
                } else {
                    summary.ai_tasks_conflict += 1;
                }
            }
        }

        emitter
            .emit(
                "run_completed",
                "info",
                None,
                None,
                "backfill ai completed",
                Some(json!({
                    "articles_scanned": summary.articles_scanned,
                    "ai_tasks_inserted": summary.ai_tasks_inserted,
                    "ai_tasks_conflict": summary.ai_tasks_conflict,
                })),
            )
            .await;
        Ok(summary)
    }
}
