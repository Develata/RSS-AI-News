//! Resume one frozen publication. Each stage owns its claim and write guards.
use rss_ai_news_publish::{REMOTE_WRITE_UNVERIFIED_KIND, git_blob_sha};
use rss_ai_news_storage::PublishRecord;

use super::{
    AuditConfirm, AuditPlan, PublishFlow, PublishRemoteStatus, PublishRenderStatus,
    PublishStoreLocalStatus, artifact::FrozenPublishInputs,
};
use crate::RuntimeError;

pub struct PublishResumeReceipt {
    pub record: PublishRecord,
    pub items: u32,
    pub started_from: String,
    pub outcome: &'static str,
}

fn refuse(id: i64, reason: impl Into<String>) -> RuntimeError {
    RuntimeError::PublishResumeRefused {
        id,
        reason: reason.into(),
    }
}

fn published(record: &PublishRecord) -> bool {
    matches!(
        record.state.as_str(),
        "published_local" | "published_remote"
    )
}

impl PublishFlow {
    pub async fn resume_record(&self, id: i64) -> Result<PublishResumeReceipt, RuntimeError> {
        let record = self.resume_row(id).await?;
        let started_from = record.state.clone();
        if published(&record) {
            return self
                .resume_receipt(record, started_from, "already_published")
                .await;
        }
        if record.local_pending_rename.is_some() {
            return Err(refuse(
                id,
                "local file rename is pending; run publish-maintenance before resuming",
            ));
        }
        let outcome = if record.last_error_kind.as_deref() == Some(REMOTE_WRITE_UNVERIFIED_KIND)
            && matches!(record.state.as_str(), "stored_local" | "failed")
        {
            self.confirm_previous_send(&record).await?;
            "remote_receipt_recovered"
        } else {
            self.resume_stages(&record).await?;
            "resumed"
        };
        let current = self.resume_row(id).await?;
        self.resume_receipt(current, started_from, outcome).await
    }

    async fn resume_row(&self, id: i64) -> Result<PublishRecord, RuntimeError> {
        self.ctx
            .publish_record_repo
            .find_by_id(id)
            .await?
            .ok_or_else(|| refuse(id, "record does not exist"))
    }

    async fn resume_receipt(
        &self,
        record: PublishRecord,
        started_from: String,
        outcome: &'static str,
    ) -> Result<PublishResumeReceipt, RuntimeError> {
        let id = record.id;
        if record.local_pending_rename.is_some() {
            return Err(refuse(
                id,
                "local file rename is pending; run publish-maintenance and check its receipt",
            ));
        }
        let present =
            |value: &Option<String>| value.as_deref().is_some_and(|s| !s.trim().is_empty());
        match record.state.as_str() {
            "published_local"
                if record.local_stored_at.is_some() && present(&record.local_path) => {}
            "published_remote"
                if record.remote_published_at.is_some()
                    && present(&record.remote_target)
                    && present(&record.commit_sha) => {}
            _ => {
                return Err(refuse(
                    id,
                    format!(
                        "state {} has no complete publication receipt; inspect the recorded time, path, target and commit",
                        record.state
                    ),
                ));
            }
        }
        let count = self
            .ctx
            .publish_item_repo
            .count_by_publish_record(record.id)
            .await?;
        let items =
            u32::try_from(count).map_err(|_| refuse(record.id, "invalid snapshot item count"))?;
        Ok(PublishResumeReceipt {
            record,
            items,
            started_from,
            outcome,
        })
    }

    async fn resume_stages(&self, record: &PublishRecord) -> Result<(), RuntimeError> {
        let id = record.id;
        match record.state.as_str() {
            "snapshot_frozen" | "rendered" | "stored_local" => {}
            "pending" => {
                return Err(refuse(
                    id,
                    "no article snapshot was frozen; publish by category and date to select articles",
                ));
            }
            _ => {
                return Err(refuse(
                    id,
                    format!(
                        "state {} has no resumable stage; inspect the recorded failure",
                        record.state
                    ),
                ));
            }
        }
        let inputs = FrozenPublishInputs::load(self.ctx.publish_record_repo.as_ref(), id).await
            .map_err(|error| refuse(id, error.to_string()))?
            .ok_or_else(|| refuse(id, "missing original rendering inputs and destination evidence; no report can be resent"))?;
        if inputs.remote_identity != record.remote_target {
            return Err(refuse(
                id,
                "the record and its frozen inputs disagree about the remote target",
            ));
        }
        if record.state != "stored_local" {
            inputs
                .check_local_target(&self.ctx, &record.category_key, &record.report_date)
                .map_err(|reason| refuse(id, reason))?;
        }
        inputs
            .check_remote_target(&self.ctx)
            .map_err(|reason| refuse(id, reason))?;
        if record.state != "snapshot_frozen" {
            let metadata = self
                .ctx
                .publish_record_repo
                .rendered_artifact_metadata(id)
                .await?;
            if !metadata.is_some_and(|artifact| artifact.relative_path == inputs.relative_path) {
                return Err(refuse(
                    id,
                    "missing original Markdown or mismatched artifact path; no report can be resent",
                ));
            }
        }
        if record.state == "snapshot_frozen" {
            let status = self.render_record_exact(id).await.status;
            if status != PublishRenderStatus::Rendered {
                return self
                    .incomplete_stage(id, "render", format!("{status:?}"))
                    .await;
            }
        }
        if record.state != "stored_local" {
            let status = self.store_local_record_exact(id).await.status;
            if !matches!(
                status,
                PublishStoreLocalStatus::StoredLocal | PublishStoreLocalStatus::PublishedLocal
            ) {
                return self
                    .incomplete_stage(id, "store_local", format!("{status:?}"))
                    .await;
            }
        }
        if record.remote_target.is_some() {
            let status = self.publish_remote_record_exact(id).await.status;
            if status != PublishRemoteStatus::PublishedRemote {
                return self
                    .incomplete_stage(id, "publish_remote", format!("{status:?}"))
                    .await;
            }
        }
        Ok(())
    }

    async fn incomplete_stage(
        &self,
        id: i64,
        stage: &str,
        status: String,
    ) -> Result<(), RuntimeError> {
        let current = self.resume_row(id).await?;
        if published(&current) && current.local_pending_rename.is_none() {
            return Ok(());
        }
        let detail = current
            .last_error
            .as_deref()
            .unwrap_or("check the active lease, retry time and remaining stage budget");
        let audit = if current.last_error_kind.as_deref() == Some(REMOTE_WRITE_UNVERIFIED_KIND) {
            "; inspect publish-audit before resending"
        } else {
            ""
        };
        Err(refuse(
            id,
            format!(
                "{stage} returned {status}, record state {}: {detail}{audit}",
                current.state
            ),
        ))
    }

    // Confirmation uses a pinned commit. It never enters a publisher's send method.
    async fn confirm_previous_send(&self, record: &PublishRecord) -> Result<(), RuntimeError> {
        let id = record.id;
        let unresolved = |reason: String| {
            refuse(
                id,
                format!("{reason}; inspect publish-audit; no remote write was issued"),
            )
        };
        let evidence = self
            .ctx
            .publish_record_repo
            .find_failed_unknown(id, time::OffsetDateTime::now_utc())
            .await?
            .ok_or_else(|| unresolved("record changed or still has an active lease".into()))?;
        let candidates = evidence.unverified_candidates();
        let [candidate] = candidates.as_slice() else {
            return Err(unresolved(
                "the original write has no unique recorded blob".into(),
            ));
        };
        if evidence.unverified_write_path.is_none() {
            return Err(unresolved("the original write has no recorded path".into()));
        }
        if let Some(inputs) = FrozenPublishInputs::load(self.ctx.publish_record_repo.as_ref(), id)
            .await
            .map_err(|error| unresolved(error.to_string()))?
        {
            let artifact = self
                .ctx
                .publish_record_repo
                .rendered_artifact(id)
                .await
                .map_err(|error| match error {
                    rss_ai_news_storage::StorageError::Corruption(reason) => unresolved(reason),
                    other => RuntimeError::from(other),
                })?
                .ok_or_else(|| unresolved("original Markdown is missing".into()))?;
            if inputs.remote_identity != record.remote_target
                || inputs.remote_path != evidence.unverified_write_path
                || inputs.relative_path != artifact.relative_path
                || git_blob_sha(artifact.markdown_content.as_bytes()) != *candidate
            {
                return Err(unresolved(
                    "the recorded write does not match the frozen report or destination".into(),
                ));
            }
        }
        let prepared = match self.verify_recorded_send(evidence).await {
            AuditPlan::Ready(prepared) => prepared,
            AuditPlan::Refused { refusal, .. } => return Err(unresolved(refusal.describe())),
        };
        match self.audit_commit(*prepared).await? {
            AuditConfirm::Confirmed(_) => Ok(()),
            AuditConfirm::Refused { refusal, .. } => Err(unresolved(refusal.describe())),
        }
    }
}
