//! The render inputs and destinations chosen at init, and the artifact produced at render.

use rss_ai_news_domain::dto::publish::RenderedReport;
use rss_ai_news_report::{
    RenderConfig, RenderTemplates, ReportError, load_frozen_items, render_markdown,
    render_relative_path,
};
use rss_ai_news_storage::{
    ClaimedPublishRecord, PublishRecordRepository, PublishState, StorageError,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{PublishFlow, PublishInitOptions, PublishRenderOptions, render_templates_from_ctx};
use crate::{context::PublishDeps, events::RunEventEmitter};

#[derive(Serialize, Deserialize)]
pub(super) struct FrozenPublishInputs {
    version: u32,
    category_display_name: String,
    report_title: String,
    templates: RenderTemplates,
    pub(super) relative_path: String,
    pub(super) local_path: Option<String>,
    pub(super) remote_identity: Option<String>,
    pub(super) remote_path: Option<String>,
}

impl FrozenPublishInputs {
    pub(super) fn capture(
        ctx: &PublishDeps,
        init: &PublishInitOptions,
        render: &PublishRenderOptions,
    ) -> Result<String, ReportError> {
        let templates = render_templates_from_ctx(ctx, render.path_template.as_deref());
        let relative_path = render_relative_path(
            &templates.path_template,
            &init.category_key,
            &init.report_date,
        )?;
        let report = path_probe(&init.category_key, &init.report_date, &relative_path);
        let local_path = local_destination(ctx, &report).map_err(ReportError::FrozenEvidence)?;
        let remote = ctx.publish_target_remote.as_ref();
        let inputs = Self {
            version: 1,
            category_display_name: render.category_display_name.clone(),
            report_title: render.report_title.clone(),
            remote_identity: init.remote_target.clone(),
            remote_path: remote.and_then(|target| target.remote_path(&relative_path)),
            templates,
            relative_path,
            local_path,
        };
        inputs
            .check_targets(ctx, &init.category_key, &init.report_date)
            .map_err(ReportError::FrozenEvidence)?;
        serde_json::to_string(&inputs)
            .map_err(|error| ReportError::FrozenEvidence(error.to_string()))
    }

    pub(super) async fn load(
        repo: &dyn PublishRecordRepository,
        id: i64,
    ) -> Result<Option<Self>, ReportError> {
        let Some(raw) = repo.frozen_inputs(id).await? else {
            return Ok(None);
        };
        let inputs: Self = serde_json::from_str(&raw).map_err(|error| {
            ReportError::FrozenEvidence(format!(
                "record {id} has unreadable render inputs: {error}"
            ))
        })?;
        if inputs.version != 1 {
            return Err(ReportError::FrozenEvidence(format!(
                "record {id} uses unsupported render inputs version {}",
                inputs.version
            )));
        }
        Ok(Some(inputs))
    }

    pub(super) fn check_targets(
        &self,
        ctx: &PublishDeps,
        category: &str,
        date: &str,
    ) -> Result<(), String> {
        self.check_local_target(ctx, category, date)?;
        self.check_remote_target(ctx)
    }

    pub(super) fn check_local_target(
        &self,
        ctx: &PublishDeps,
        category: &str,
        date: &str,
    ) -> Result<(), String> {
        let report = path_probe(category, date, &self.relative_path);
        let current_local = local_destination(ctx, &report)?;
        if self.local_path.is_none() || current_local != self.local_path {
            return Err(format!(
                "local destination changed or cannot be verified: recorded {:?}, configured {:?}",
                self.local_path, current_local
            ));
        }
        Ok(())
    }

    pub(super) fn check_remote_target(&self, ctx: &PublishDeps) -> Result<(), String> {
        let remote = ctx.publish_target_remote.as_ref();
        let current_identity = remote.and_then(|target| target.target_identity());
        let current_path = remote.and_then(|target| target.remote_path(&self.relative_path));
        if remote.is_some() != self.remote_identity.is_some()
            || self.remote_identity != current_identity
            || self.remote_path != current_path
            || (remote.is_some() && current_path.is_none())
        {
            return Err(format!(
                "remote destination changed or cannot be verified: recorded {:?} {:?}, configured {:?} {:?}",
                self.remote_identity, self.remote_path, current_identity, current_path
            ));
        }
        Ok(())
    }

    pub(super) fn render_config(self, generated_at: OffsetDateTime) -> RenderConfig {
        RenderConfig {
            category_display_name: self.category_display_name,
            report_title: self.report_title,
            generated_at,
            templates: self.templates,
        }
    }
}

fn path_probe(category: &str, date: &str, path: &str) -> RenderedReport {
    RenderedReport {
        publish_record_id: 0,
        category_key: category.into(),
        report_date: date.into(),
        relative_path: path.into(),
        markdown_content: String::new(),
    }
}

fn local_destination(ctx: &PublishDeps, report: &RenderedReport) -> Result<Option<String>, String> {
    ctx.publish_target_local
        .local_path(report)
        .map(|path| {
            std::path::absolute(&path)
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|error| format!("cannot resolve local destination {path:?}: {error}"))
        })
        .transpose()
}

/// New publications deliver the checked bytes stored by render. Only a legacy
/// caller can supply rendering options for a pre-migration record.
pub(super) enum DeliveryTarget {
    Local,
    Remote,
}

pub(super) async fn report_for_delivery(
    ctx: &PublishDeps,
    claimed: &ClaimedPublishRecord,
    destination: DeliveryTarget,
    legacy: impl FnOnce() -> Option<RenderConfig>,
) -> Result<(RenderedReport, Vec<i64>), ReportError> {
    let repo = ctx.publish_record_repo.as_ref();
    if let Some(inputs) = FrozenPublishInputs::load(repo, claimed.id).await? {
        match destination {
            DeliveryTarget::Local => {
                inputs.check_local_target(ctx, &claimed.category_key, &claimed.report_date)
            }
            DeliveryTarget::Remote => inputs.check_remote_target(ctx),
        }
        .map_err(ReportError::FrozenEvidence)?;
        let artifact = repo
            .rendered_artifact(claimed.id)
            .await
            .map_err(|error| match error {
                StorageError::Corruption(message) => ReportError::FrozenEvidence(message),
                other => ReportError::Storage(other),
            })?
            .ok_or_else(|| {
                ReportError::FrozenEvidence(format!("record {} has no stored Markdown", claimed.id))
            })?;
        if artifact.relative_path != inputs.relative_path {
            return Err(ReportError::FrozenEvidence(format!(
                "record {} has inconsistent artifact and frozen paths",
                claimed.id
            )));
        }
        let article_ids = ctx
            .publish_item_repo
            .article_ids_by_publish_record(claimed.id)
            .await?;
        let report = RenderedReport {
            publish_record_id: claimed.id,
            category_key: claimed.category_key.clone(),
            report_date: claimed.report_date.clone(),
            relative_path: artifact.relative_path,
            markdown_content: artifact.markdown_content,
        };
        return Ok((report, article_ids));
    }
    let config = legacy().ok_or_else(|| {
        ReportError::FrozenEvidence(format!("record {} has no frozen render inputs", claimed.id))
    })?;
    let items = load_frozen_items(ctx.publish_item_repo.as_ref(), claimed.id).await?;
    let report = render_markdown(
        claimed.id,
        &claimed.category_key,
        &claimed.report_date,
        &items,
        &config,
    )?;
    Ok((
        report,
        items.into_iter().map(|item| item.article_id).collect(),
    ))
}

impl PublishFlow {
    pub(super) async fn release_evidence_refusal(
        &self,
        id: i64,
        owner: &str,
        state: PublishState,
        message: &str,
        recovering: bool,
        emitter: &RunEventEmitter<'_>,
    ) {
        let kind = if recovering {
            rss_ai_news_publish::REMOTE_WRITE_UNVERIFIED_KIND
        } else {
            "frozen_publish_evidence"
        };
        match self
            .ctx
            .publish_record_repo
            .release_ownership_conflict(id, owner, state, message, kind, OffsetDateTime::now_utc())
            .await
        {
            Ok(true) => {}
            Ok(false) => tracing::warn!(id, "frozen evidence refusal lost the lease"),
            Err(error) => tracing::warn!(id, ?error, "failed to release frozen evidence refusal"),
        }
        emitter
            .emit(
                "publish_failed",
                "warn",
                Some("publish_record"),
                Some(id),
                message,
                Some(serde_json::json!({"error_kind": kind})),
            )
            .await;
    }
}
