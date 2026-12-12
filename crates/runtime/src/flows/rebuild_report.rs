use std::sync::Arc;

use rss_ai_news_domain::dto::publish::RenderedReport;
use rss_ai_news_report::{RenderConfig, RenderTemplates, rebuild_markdown};
use time::OffsetDateTime;

use crate::context::RebuildReportDeps;
use crate::error::RuntimeError;

pub struct RebuildReportFlow {
    ctx: Arc<RebuildReportDeps>,
}

#[derive(Debug, Clone)]
pub struct RebuildReportOptions {
    pub publish_record_id: i64,
    pub category_display_name: String,
    pub report_title: String,
    pub generated_at_override: Option<OffsetDateTime>,
}

impl RebuildReportFlow {
    pub fn new(ctx: Arc<RebuildReportDeps>) -> Self {
        Self { ctx }
    }

    pub async fn rebuild(
        &self,
        opts: RebuildReportOptions,
    ) -> Result<RenderedReport, RuntimeError> {
        let record = self
            .ctx
            .publish_record_repo
            .find_by_id(opts.publish_record_id)
            .await?
            .ok_or_else(|| {
                RuntimeError::Config(format!(
                    "publish_record {} not found",
                    opts.publish_record_id
                ))
            })?;
        if opts.generated_at_override.is_none()
            && let Some(artifact) = self
                .ctx
                .publish_record_repo
                .rendered_artifact(record.id)
                .await?
        {
            return Ok(RenderedReport {
                publish_record_id: record.id,
                category_key: record.category_key,
                report_date: record.report_date,
                relative_path: artifact.relative_path,
                markdown_content: artifact.markdown_content,
            });
        }
        if opts.generated_at_override.is_none()
            && record.rendered_at.is_some()
            && self
                .ctx
                .publish_record_repo
                .frozen_inputs(record.id)
                .await?
                .is_some()
        {
            return Err(rss_ai_news_report::ReportError::FrozenEvidence(format!(
                "record {} reached render but its original Markdown is missing",
                record.id
            ))
            .into());
        }
        let generated_at = opts
            .generated_at_override
            .or(record.rendered_at)
            .unwrap_or_else(OffsetDateTime::now_utc);
        let render_config = RenderConfig {
            category_display_name: opts.category_display_name,
            report_title: opts.report_title,
            generated_at,
            templates: render_templates_from_ctx(&self.ctx),
        };
        Ok(rebuild_markdown(
            self.ctx.publish_record_repo.as_ref(),
            self.ctx.publish_item_repo.as_ref(),
            opts.publish_record_id,
            &render_config,
        )
        .await?)
    }
}

fn render_templates_from_ctx(ctx: &RebuildReportDeps) -> RenderTemplates {
    let template = &ctx.template;
    RenderTemplates {
        path_template: template.path_template.clone(),
        frontmatter_template: template.frontmatter_template.clone(),
        report_template: template.report_template.clone(),
        item_template: template.item_template.clone(),
    }
}
