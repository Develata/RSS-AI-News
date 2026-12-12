//! [`PublishFlow`] 的 render 阶段：claim → 渲染报告 → 推进 publish_record。

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_report::{RenderConfig, ReportError};
use rss_ai_news_storage::{
    ClaimRequest, NewRenderArtifact, PublishAdvanceExtras, PublishState, PublishTimestampField,
    build_owner_id, lease_expires_at,
};
use time::{Duration, OffsetDateTime};

use super::PublishFlow;
use super::artifact::FrozenPublishInputs;
use super::dto::{PublishRenderOptions, PublishRenderOutcome, PublishRenderStatus};
use super::{render_templates_from_ctx, report_timestamp};
use crate::events::RunEventEmitter;

const PHASE: &str = "render";

impl PublishFlow {
    pub async fn render(&self, opts: PublishRenderOptions) -> PublishRenderOutcome {
        self.render_record_inner(None, Some(opts)).await
    }

    pub async fn render_record(
        &self,
        publish_record_id: i64,
        opts: PublishRenderOptions,
    ) -> PublishRenderOutcome {
        self.render_record_inner(Some(publish_record_id), Some(opts))
            .await
    }

    pub(super) async fn render_record_exact(&self, id: i64) -> PublishRenderOutcome {
        self.render_record_inner(Some(id), None).await
    }

    async fn render_record_inner(
        &self,
        publish_record_id: Option<i64>,
        opts: Option<PublishRenderOptions>,
    ) -> PublishRenderOutcome {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };

        // W15 §5：publish CLI 断点续跑时 render 可能是本次 run 的首次 claim
        // （record 停在 snapshot_frozen 时跳过 freeze），故同样接 ① + ②
        // （codex W15-P4 复审）。幂等且 count=0 静默，与 freeze 重复无害。
        if opts.is_some() {
            self.run_publish_maintenance(&emitter).await;
        }

        // One timestamp for the claim, the rendered `{generated_at}` and the
        // persisted `rendered_at` (normalised so it survives the DB round trip).
        let now = report_timestamp(OffsetDateTime::now_utc());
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
                .claim_publish_by_ids(&claim, PublishState::SnapshotFrozen, &[publish_record_id])
                .await
        } else {
            self.ctx
                .publish_record_repo
                .claim_frozen_for_render(&claim)
                .await
        };
        let claimed = match claimed_result {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!("claim frozen for render failed: {error}");
                return PublishRenderOutcome {
                    publish_record_id: 0,
                    status: PublishRenderStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                };
            }
        };
        let claimed = match claimed.into_iter().next() {
            Some(claimed) => claimed,
            None => {
                return PublishRenderOutcome {
                    publish_record_id: 0,
                    status: PublishRenderStatus::NothingToClaim,
                };
            }
        };

        let repo = self.ctx.publish_record_repo.as_ref();
        let rendered = async {
            let inputs = FrozenPublishInputs::load(repo, claimed.id).await?;
            let frozen_path = inputs.as_ref().map(|inputs| inputs.relative_path.clone());
            let config = match (inputs, opts) {
                (Some(inputs), _) => inputs.render_config(now),
                (None, Some(opts)) => RenderConfig {
                    category_display_name: opts.category_display_name,
                    report_title: opts.report_title,
                    generated_at: now,
                    templates: render_templates_from_ctx(&self.ctx, opts.path_template.as_deref()),
                },
                (None, None) => {
                    return Err(ReportError::FrozenEvidence(format!(
                        "record {} has no frozen render inputs",
                        claimed.id
                    )));
                }
            };
            let items = rss_ai_news_report::load_frozen_items(
                self.ctx.publish_item_repo.as_ref(),
                claimed.id,
            )
            .await?;
            let mut report = rss_ai_news_report::render_markdown(
                claimed.id,
                &claimed.category_key,
                &claimed.report_date,
                &items,
                &config,
            )?;
            let frozen = frozen_path.is_some();
            if let Some(path) = frozen_path {
                report.relative_path = path;
            }
            Ok((report, frozen))
        }
        .await;
        let (report, frozen) = match rendered {
            Ok(rendered) => rendered,
            Err(error) => {
                if let ReportError::FrozenEvidence(message) = &error {
                    self.release_evidence_refusal(
                        claimed.id,
                        &owner,
                        PublishState::SnapshotFrozen,
                        message,
                        false,
                        &emitter,
                    )
                    .await;
                } else {
                    self.fail_claimed(claimed.id, &owner, &error, PHASE, now, &emitter)
                        .await;
                }
                return PublishRenderOutcome {
                    publish_record_id: claimed.id,
                    status: PublishRenderStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                };
            }
        };
        let advanced = if frozen {
            repo.commit_rendered_artifact(
                claimed.id,
                &owner,
                now,
                &NewRenderArtifact {
                    relative_path: &report.relative_path,
                    markdown_content: &report.markdown_content,
                },
            )
            .await
        } else {
            repo.release_advance(
                claimed.id,
                &owner,
                PublishState::SnapshotFrozen,
                PublishState::Rendered,
                PublishTimestampField::RenderedAt,
                now,
                PublishAdvanceExtras::default(),
            )
            .await
        };
        match advanced {
            Ok(true) => PublishRenderOutcome {
                publish_record_id: claimed.id,
                status: PublishRenderStatus::Rendered,
            },
            Ok(false) => PublishRenderOutcome {
                publish_record_id: claimed.id,
                status: PublishRenderStatus::Conflicted,
            },
            Err(error) => {
                tracing::error!("release_advance to rendered failed: {error}");
                PublishRenderOutcome {
                    publish_record_id: claimed.id,
                    status: PublishRenderStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                }
            }
        }
    }
}
