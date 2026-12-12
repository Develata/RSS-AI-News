//! Install an already staged local report in committed publication order.

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::StagedRename;
use rss_ai_news_storage::LocalInstallDecision;

use super::PublishFlow;

pub(super) struct InstallError {
    pub message: String,
    pub kind: String,
}

impl InstallError {
    fn from_error(error: &dyn ClassifiedError) -> Self {
        Self {
            message: error.display_user(),
            kind: error.error_kind().to_string(),
        }
    }
}

impl PublishFlow {
    pub(super) async fn install_committed_local(
        &self,
        id: i64,
        temp: &str,
        path: &str,
    ) -> Result<StagedRename, InstallError> {
        let guard = match self
            .ctx
            .publish_record_repo
            .lock_local_install(id, temp, path)
            .await
            .map_err(|error| InstallError::from_error(&error))?
        {
            LocalInstallDecision::Missing => return Ok(StagedRename::AlreadyInPlace),
            LocalInstallDecision::Superseded => {
                self.ctx
                    .publish_target_local
                    .discard_staged_local(temp)
                    .await;
                return Ok(StagedRename::AlreadyInPlace);
            }
            LocalInstallDecision::Current(guard) => guard,
        };
        let target = self.ctx.publish_target_local.clone();
        let temp = temp.to_owned();
        let path = path.to_owned();
        // Dropping an async waiter cannot cancel an in-flight filesystem rename.
        // The installation task therefore owns the path lock through fsync and acknowledgement.
        tokio::spawn(async move {
            let result = target
                .commit_staged_local(&temp, &path)
                .await
                .map_err(|error| InstallError::from_error(&error))?;
            if result != StagedRename::Missing {
                guard.complete().await.map_err(|error| InstallError {
                    message: format!(
                        "renamed, but the mark was not cleared: {}",
                        error.display_user()
                    ),
                    kind: error.error_kind().into(),
                })?;
            }
            Ok(result)
        })
        .await
        .map_err(|error| InstallError {
            kind: "local_install_task".into(),
            message: format!("local installation task did not finish: {error}"),
        })?
    }
}
