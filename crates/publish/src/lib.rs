//! Local + remote (GitHub) publishing of rendered reports.

pub mod deadline;
pub mod error;
pub mod github;
pub mod local;
pub mod target;

pub use deadline::with_request_deadline;
pub use error::{GitHubRequestContext, PublishError, REMOTE_WRITE_UNVERIFIED_KIND};
pub use github::{GitHubTarget, GitHubTargetConfig, git_blob_sha, is_canonical_remote_path};
pub use local::{LocalFsTarget, replace_file_atomically};
pub use target::{
    PathHistory, PublishTarget, PublishedArtifact, PublishedBatchArtifact, RemoteCommit,
    RemoteEntry, RemotePathState, StagedLocalWrite, StagedRename, WriteGuard,
};
