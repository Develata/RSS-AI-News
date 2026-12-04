use std::sync::Arc;

use async_trait::async_trait;
use rss_ai_news_domain::dto::publish::{RemoteBlob, RenderedReport};

use crate::error::PublishError;

#[derive(Debug, Clone)]
pub struct PublishedArtifact {
    pub local_path: Option<String>,
    pub commit_sha: Option<String>,
    pub remote_target: Option<String>,
}

/// R8 P6: the tree entry a destination holds at one path at one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteEntry {
    /// Nothing at the path.
    Absent,
    /// A regular file (git mode `100644` or `100755`) and its blob id.
    File { blob_sha: String },
    /// Something other than a regular file: `symlink` (`120000`),
    /// `submodule` (`160000`), `directory` (`040000`) or another mode.
    NotAFile { kind: String },
}

/// R7 L3 / R8 P6: what the destination holds at one path at one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePathState {
    /// The commit the path was read at.
    pub commit: String,
    pub entry: RemoteEntry,
    /// The receipt a record published at the path carries.
    pub receipt_target: String,
}

impl RemotePathState {
    /// The blob of a regular file at the path; `None` = absent or not a
    /// regular file.
    pub fn file_blob(&self) -> Option<&str> {
        match &self.entry {
            RemoteEntry::File { blob_sha } => Some(blob_sha),
            _ => None,
        }
    }
}

/// R8 D1: the commits that touched a path, as far as one read goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathHistory {
    /// At most the requested number, in the order the destination lists
    /// them.
    pub commits: Vec<RemoteCommit>,
    /// More commits than requested touched the path in the range.
    pub truncated: bool,
}

/// R8 D2: a report written to a temp file next to its final local path,
/// not yet in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedLocalWrite {
    /// The temp file (in the destination's directory).
    pub temp_path: String,
    /// The final path, spelled as configured (`publish_records.local_path`).
    pub local_path: String,
}

/// R8 D2 / R9 Q5: what renaming a staged local write into place did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedRename {
    Renamed,
    /// The temp file is gone and the destination holds the committed report
    /// (an earlier rename took it).
    AlreadyInPlace,
    /// The temp file is gone and the destination does not hold the
    /// committed report: the report is missing or stale there.
    Missing,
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

    /// R8 P6 / D1: read-only, the commit the destination's branch points at
    /// now (one read, to pin every later read of an audit or a settle).
    /// The default answers with a retryable error.
    async fn head_commit(&self) -> Result<String, PublishError> {
        Err(PublishError::api(
            501,
            "this publish target cannot read its head",
        ))
    }

    /// R8 D1: read-only, the blob id at final path `path` at `commit`
    /// (`None` = nothing there). The default answers with a retryable
    /// error.
    async fn remote_blob_at(
        &self,
        _path: &str,
        _commit: &str,
    ) -> Result<Option<String>, PublishError> {
        Err(PublishError::api(
            501,
            "this publish target cannot read a remote path",
        ))
    }

    /// R7 L3 / R8 P6 (`publish-audit`): read-only, the tree entry at final
    /// path `path` at `commit` — a regular file and its blob, nothing, or
    /// something else (a symlink, a submodule, a directory). Never writes.
    /// The default answers with a retryable error.
    async fn inspect_remote_path(
        &self,
        _path: &str,
        _commit: &str,
    ) -> Result<RemotePathState, PublishError> {
        Err(PublishError::api(
            501,
            "this publish target cannot inspect a remote path",
        ))
    }

    /// R7 L3 / R8 D1: read-only, up to `limit` commits reachable from
    /// `at_commit` that touched final path `path`, from `since` on (`None`
    /// = no bound), and whether more did. The default answers with a
    /// retryable error.
    async fn path_history(
        &self,
        _path: &str,
        _at_commit: &str,
        _since: Option<time::OffsetDateTime>,
        _limit: u32,
    ) -> Result<PathHistory, PublishError> {
        Err(PublishError::api(
            501,
            "this publish target cannot list the history of a path",
        ))
    }

    /// R8 P5: the same kind of target, with the same credentials, for the
    /// destination `identity` (as [`Self::target_identity`] spells it,
    /// e.g. `owner/repo:branch`); `None` = this target cannot, or the
    /// identity is malformed. Used only for read-only checks and a receipt.
    fn for_destination(&self, _identity: &str) -> Option<Arc<dyn PublishTarget>> {
        None
    }

    /// R8 D2: writes `report` to a fresh temp file next to its final local
    /// path, leaving that path untouched; [`Self::commit_staged_local`]
    /// renames it into place after the record is committed. `None` = this
    /// target cannot stage (the default): the caller writes with
    /// [`Self::publish`].
    async fn stage_local(
        &self,
        _report: &RenderedReport,
    ) -> Result<Option<StagedLocalWrite>, PublishError> {
        Ok(None)
    }

    /// R8 D2: renames the staged temp file `temp_path` to the final path
    /// `local_path` (same directory). A failure leaves the temp file in
    /// place for a later attempt.
    async fn commit_staged_local(
        &self,
        _temp_path: &str,
        _local_path: &str,
    ) -> Result<StagedRename, PublishError> {
        Err(PublishError::InvalidPath(
            "this publish target stages no local writes".to_string(),
        ))
    }

    /// R8 D2: removes a staged temp file that will not be committed.
    async fn discard_staged_local(&self, _temp_path: &str) {}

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
