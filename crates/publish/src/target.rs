use async_trait::async_trait;
use rss_ai_news_domain::dto::publish::{RemoteBlob, RenderedReport};

use crate::error::PublishError;

#[derive(Debug, Clone)]
pub struct PublishedArtifact {
    pub local_path: Option<String>,
    pub commit_sha: Option<String>,
    pub remote_target: Option<String>,
}

/// R7 L3: what the destination holds at one path at one fixed head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePathState {
    pub head_commit: String,
    /// The git blob id at the path; `None` = no file there.
    pub blob_sha: Option<String>,
    /// The receipt a record published at the path carries.
    pub receipt_target: String,
}

/// R7 L3: one commit of the destination's branch that touched a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCommit {
    pub sha: String,
    pub date: Option<String>,
    /// The first line of the commit message.
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PublishedBatchArtifact {
    pub artifacts: Vec<PublishedArtifact>,
    pub commit_sha: Option<String>,
}

/// R5-9: asked by a target right before each request that changes the
/// destination (a contents PUT, a branch ref PATCH), after the reads the
/// request is conditional on — and (R6) before it reports a receipt for
/// content the destination already held, which the caller then takes as its
/// write. `Err` = do not send: the caller no longer owns the write (another
/// worker took it over) or cannot tell. The target returns that error and
/// sends nothing more for the call.
#[async_trait]
pub trait WriteGuard: Send + Sync {
    async fn confirm(&self) -> Result<(), PublishError>;
}

#[async_trait]
pub trait PublishTarget: Send + Sync {
    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError>;

    /// [`Self::publish`], with `guard` confirmed right before the mutating
    /// request. The default confirms once before calling [`Self::publish`];
    /// a target with its own reads before the write (GitHub) confirms after
    /// them instead.
    async fn publish_guarded(
        &self,
        report: &RenderedReport,
        guard: &dyn WriteGuard,
    ) -> Result<PublishedArtifact, PublishError> {
        guard.confirm().await?;
        self.publish(report).await
    }

    /// [`Self::publish_many`] with `guard`, as [`Self::publish_guarded`].
    async fn publish_many_guarded(
        &self,
        reports: &[RenderedReport],
        guard: &dyn WriteGuard,
    ) -> Result<PublishedBatchArtifact, PublishError> {
        guard.confirm().await?;
        self.publish_many(reports).await
    }

    /// Stable identity of the destination this target writes to, in the form
    /// stored in `publish_records.remote_target` at init (`owner/repo:branch`
    /// for GitHub). The remote stage refuses to send a record whose stored
    /// identity differs. `None` = the target declares no identity (local
    /// targets, test doubles); no comparison is made.
    fn target_identity(&self) -> Option<String> {
        None
    }

    /// Read-only receipt lookup after an attempt whose outcome is unknown
    /// (the write was cancelled by the deadline, or its response was lost):
    /// `Some` with one artifact per report, in order, iff the destination
    /// already holds every report byte for byte; `None` = not there, or the
    /// target cannot tell (the default). Never writes.
    async fn find_published(
        &self,
        _reports: &[RenderedReport],
    ) -> Result<Option<PublishedBatchArtifact>, PublishError> {
        Ok(None)
    }

    /// R6: whether [`Self::publish_many`] lands all reports or none (GitHub:
    /// one commit, one ref update). The default `false` makes the runtime
    /// publish a batch member by member through the single-report path, so
    /// each member gets its own result and release.
    fn batch_is_atomic(&self) -> bool {
        false
    }

    /// B2: the local path a write of `report` would be recorded with
    /// (`publish_records.local_path`), computed without writing. `None` = the
    /// target writes no local file (the default) or the path is invalid.
    fn local_path(&self, _report: &RenderedReport) -> Option<String> {
        None
    }

    /// R5-2: the destination path and blob a write of `report` would put
    /// there, recorded with a write whose outcome is not on record so that
    /// its recovery checks the same blob at the same path even after the
    /// configured paths or templates change. Pure, no request. `None` = the
    /// target records nothing (the default); such a record's recovery
    /// re-renders and uses [`Self::find_published`].
    fn remote_blob(&self, _report: &RenderedReport) -> Option<RemoteBlob> {
        None
    }

    /// R5-5: the receipt (`PublishedArtifact::remote_target`) this target
    /// gives a report written at final `path`, so the stage can find another
    /// record already published there. `None` = the target cannot tell (the
    /// default); no such check is made.
    fn receipt_target(&self, _path: &str) -> Option<String> {
        None
    }

    /// R6: read-only lookup of the writes a record was cleared to send to
    /// `path` (its candidate set): at one read of the destination's head,
    /// `Some((receipt, blob))` iff the blob at `path` is one of `candidates`
    /// (the receipt names that head), `None` = the path is absent or holds
    /// another blob. Never writes. Only a target whose [`Self::remote_blob`]
    /// records blobs is asked; the default answers with a retryable error,
    /// which leaves the recovery unsettled rather than reading as "absent".
    async fn find_remote_blobs(
        &self,
        _path: &str,
        _candidates: &[String],
    ) -> Result<Option<(PublishedArtifact, String)>, PublishError> {
        Err(PublishError::api(
            501,
            "this publish target cannot look up a recorded write",
        ))
    }

    /// R7 L3: the final destination path this target gives a report's
    /// relative path (GitHub: the configured prefix joined); `None` = the
    /// target names no remote paths, or the path is invalid.
    fn remote_path(&self, _relative_path: &str) -> Option<String> {
        None
    }

    /// R7 L3 (`publish-audit`): read-only, what the destination holds at
    /// final path `path` at one fixed head: the head and the blob there
    /// (`None` = no file). Never writes. The default answers with a
    /// retryable error.
    async fn inspect_remote_path(&self, _path: &str) -> Result<RemotePathState, PublishError> {
        Err(PublishError::api(
            501,
            "this publish target cannot inspect a remote path",
        ))
    }

    /// R7 L3 (`publish-audit`): read-only, up to `limit` commits of the
    /// destination's branch that touched final path `path`, newest first,
    /// from `since` on (`None` = no bound). The default answers with a
    /// retryable error.
    async fn path_history(
        &self,
        _path: &str,
        _since: Option<time::OffsetDateTime>,
        _limit: u32,
    ) -> Result<Vec<RemoteCommit>, PublishError> {
        Err(PublishError::api(
            501,
            "this publish target cannot list the history of a path",
        ))
    }

    async fn publish_many(
        &self,
        reports: &[RenderedReport],
    ) -> Result<PublishedBatchArtifact, PublishError> {
        let mut artifacts = Vec::with_capacity(reports.len());
        let mut commit_sha = None;
        for report in reports {
            let artifact = self.publish(report).await?;
            if artifact.commit_sha.is_some() {
                commit_sha = artifact.commit_sha.clone();
            }
            artifacts.push(artifact);
        }
        Ok(PublishedBatchArtifact {
            artifacts,
            commit_sha,
        })
    }
}
